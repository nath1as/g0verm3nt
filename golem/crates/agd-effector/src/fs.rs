//! Blocking file primitives behind `Host`: stat, bounded read, atomic write.

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agd_proto::effect::{EffectErrorCode, EffectResponse, FileContent, FileKind, WriteExpectation};

type Failure = (EffectErrorCode, String);

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn io_failure(err: &std::io::Error, path: &Path) -> Failure {
    let code = match err.kind() {
        ErrorKind::NotFound => EffectErrorCode::NotFound,
        ErrorKind::PermissionDenied => EffectErrorCode::PermissionDenied,
        ErrorKind::IsADirectory => EffectErrorCode::IsDirectory,
        _ => EffectErrorCode::Io,
    };
    (code, format!("{}: {err}", path.display()))
}

pub(crate) fn error(f: Failure) -> EffectResponse {
    EffectResponse::Error {
        code: f.0,
        message: f.1,
    }
}

fn mtime_ns(meta: &fs::Metadata) -> i128 {
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

pub(crate) fn hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(crate) fn stat(path: &Path) -> EffectResponse {
    let is_symlink = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    match fs::metadata(path) {
        Ok(meta) => EffectResponse::Stat {
            exists: true,
            kind: if meta.is_file() {
                FileKind::File
            } else if meta.is_dir() {
                FileKind::Dir
            } else {
                FileKind::Other
            },
            size: meta.len(),
            mtime_ns: mtime_ns(&meta),
            is_symlink,
        },
        Err(err) if err.kind() == ErrorKind::NotFound => EffectResponse::Stat {
            exists: false,
            kind: FileKind::Other,
            size: 0,
            mtime_ns: 0,
            is_symlink,
        },
        Err(err) => error(io_failure(&err, path)),
    }
}

pub(crate) fn read(path: &Path, max_bytes: u64, if_hash_differs: Option<&str>) -> EffectResponse {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) => return error(io_failure(&err, path)),
    };
    if meta.is_dir() {
        return error((
            EffectErrorCode::IsDirectory,
            format!("{}: is a directory", path.display()),
        ));
    }
    let mut bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) => return error(io_failure(&err, path)),
    };
    let hash = hash_hex(&bytes);
    let mtime = mtime_ns(&meta);
    if if_hash_differs == Some(hash.as_str()) {
        return EffectResponse::NotModified {
            hash,
            mtime_ns: mtime,
        };
    }
    let size = bytes.len() as u64;
    let truncated = size > max_bytes;
    if truncated {
        // Cut on a char boundary when the whole file is valid UTF-8, so text stays `Utf8`.
        let mut cut = usize::try_from(max_bytes)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        if let Ok(text) = std::str::from_utf8(&bytes) {
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
        }
        bytes.truncate(cut);
    }
    EffectResponse::Read {
        content: FileContent::from_bytes(bytes),
        hash,
        size,
        mtime_ns: mtime,
        truncated,
    }
}

/// Removes the temp file unless disarmed (success path renames it away).
struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

pub(crate) fn write(
    path: &Path,
    content: &FileContent,
    create_dirs: bool,
    expect: &WriteExpectation,
) -> EffectResponse {
    let bytes = match content.to_bytes() {
        Ok(b) => b,
        Err(msg) => {
            return error((EffectErrorCode::Io, format!("invalid file content: {msg}")));
        }
    };
    // Write through a symlink like an in-place write would, instead of replacing the link.
    let target = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    };
    if fs::metadata(&target).is_ok_and(|m| m.is_dir()) {
        return error((
            EffectErrorCode::IsDirectory,
            format!("{}: is a directory", path.display()),
        ));
    }
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if create_dirs && let Err(err) = fs::create_dir_all(&parent) {
        return error(io_failure(&err, &parent));
    }

    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.agd-tmp-{}-{seq}", std::process::id()));

    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
    {
        Ok(f) => f,
        Err(err) => return error(io_failure(&err, &tmp)),
    };
    let mut guard = TempGuard(Some(tmp.clone()));

    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        return error(io_failure(&err, &tmp));
    }
    // Keep the mode of an existing file (executable bits and so on).
    if let Ok(existing) = fs::metadata(&target) {
        let _ = fs::set_permissions(&tmp, existing.permissions());
    }

    // Checked immediately before the rename.
    match expect {
        WriteExpectation::Any => {}
        WriteExpectation::Absent => {
            if fs::symlink_metadata(&target).is_ok() {
                return error((
                    EffectErrorCode::ExpectationFailed,
                    format!(
                        "{}: expected file to be absent but it exists",
                        path.display()
                    ),
                ));
            }
        }
        WriteExpectation::Hash(want) => match fs::read(&target) {
            Ok(current) => {
                let have = hash_hex(&current);
                if &have != want {
                    return error((
                        EffectErrorCode::ExpectationFailed,
                        format!(
                            "{}: content hash {have} does not match expected {want}",
                            path.display()
                        ),
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return error((
                    EffectErrorCode::ExpectationFailed,
                    format!(
                        "{}: expected existing content but file is absent",
                        path.display()
                    ),
                ));
            }
            Err(err) => return error(io_failure(&err, &target)),
        },
    }

    if let Err(err) = fs::rename(&tmp, &target) {
        return error(io_failure(&err, &target));
    }
    guard.0 = None;

    let mtime = file.metadata().map(|m| mtime_ns(&m)).unwrap_or(0);
    EffectResponse::Written {
        hash: hash_hex(&bytes),
        size: bytes.len() as u64,
        mtime_ns: mtime,
    }
}

/// Canonical form of `path`: symlinks resolved on the nearest existing ancestor, the rest of
/// the (non-existent) tail appended unchanged. `None` when no ancestor can be resolved.
pub fn realpath_nearest(path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match fs::canonicalize(&current) {
            Ok(mut canon) => {
                for seg in tail.into_iter().rev() {
                    canon.push(seg);
                }
                return Some(canon);
            }
            Err(_) => {
                let name = current.file_name()?.to_os_string();
                tail.push(name);
                if !current.pop() {
                    return None;
                }
            }
        }
    }
}
