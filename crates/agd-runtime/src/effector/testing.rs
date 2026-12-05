//! A recording [`Effector`] backed by an in-memory file map, for tests only. It performs no
//! host access at all: tests assert on [`RecordingEffector::requests`].

use std::collections::BTreeMap;
use std::sync::Mutex;

use agd_proto::effect::{
    EffectErrorCode, EffectRequest, EffectResponse, FileContent, FileKind, FolderEntry, HostInfo,
    SandboxCapabilities, SearchHit, WriteExpectation,
};

use super::{EffectFuture, Effector};

/// Path -> (bytes, mtime_ns).
pub(crate) type Files = BTreeMap<String, (Vec<u8>, i128)>;

type ExecHandler = Box<dyn FnMut(&EffectRequest, &mut Files) -> EffectResponse + Send>;

pub(crate) const WS_ROOT: &str = "/ws";
pub(crate) const HOME: &str = "/home/tester";

pub(crate) struct RecordingEffector {
    host: Mutex<Option<HostInfo>>,
    mode: Mutex<Option<String>>,
    files: Mutex<Files>,
    requests: Mutex<Vec<EffectRequest>>,
    exec: Mutex<Option<ExecHandler>>,
    clock: Mutex<i128>,
    /// The folders `opened_folders` reports; a `FolderOpen` answers with the paths and opens
    /// nothing unless `folder_reply` says otherwise.
    opened: Mutex<Vec<FolderEntry>>,
    folder_reply: Mutex<Option<EffectResponse>>,
    typed: Mutex<Vec<String>>,
}

fn host_info(workspace_root: &str) -> HostInfo {
    HostInfo {
        host_id: "recording-host".to_string(),
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        home: HOME.to_string(),
        workspace_root: workspace_root.to_string(),
        temp_dir: "/tmp".to_string(),
        sandbox: SandboxCapabilities {
            bwrap_path: None,
            bwrap_available: false,
            bwrap_error: Some("recording effector".to_string()),
            landlock_lsm_enabled: false,
            landlock_abi: None,
        },
        has_git: true,
        has_rg: false,
    }
}

impl RecordingEffector {
    /// `files` are `(absolute path, content)` pairs.
    pub(crate) fn new(files: &[(&str, &str)]) -> Self {
        let mut map = Files::new();
        for (i, (path, content)) in files.iter().enumerate() {
            map.insert(
                (*path).to_string(),
                (content.as_bytes().to_vec(), 1_000 + i as i128),
            );
        }
        Self {
            host: Mutex::new(Some(host_info(WS_ROOT))),
            mode: Mutex::new(None),
            files: Mutex::new(map),
            requests: Mutex::new(Vec::new()),
            exec: Mutex::new(None),
            clock: Mutex::new(10_000),
            opened: Mutex::new(Vec::new()),
            folder_reply: Mutex::new(None),
            typed: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn without_host(self) -> Self {
        *self.host.lock().unwrap() = None;
        self
    }

    /// Attaches a different host (or none) while tools hold the effector.
    pub(crate) fn set_host(&self, host: Option<HostInfo>) {
        *self.host.lock().unwrap() = host;
    }

    pub(crate) fn default_host(&self) -> HostInfo {
        host_info(WS_ROOT)
    }

    pub(crate) fn set_exec_handler(
        &self,
        f: impl FnMut(&EffectRequest, &mut Files) -> EffectResponse + Send + 'static,
    ) {
        *self.exec.lock().unwrap() = Some(Box::new(f));
    }

    pub(crate) fn set_workspace_mode(&self, mode: &str) {
        *self.mode.lock().unwrap() = Some(mode.to_string());
    }

    pub(crate) fn set_opened(&self, folders: &[&str]) {
        *self.opened.lock().unwrap() = folders
            .iter()
            .map(|p| FolderEntry {
                path: (*p).to_string(),
                mode: "auto".to_string(),
            })
            .collect();
    }

    pub(crate) fn set_folder_reply(&self, reply: EffectResponse) {
        *self.folder_reply.lock().unwrap() = Some(reply);
    }

    /// The text `note_user_text` was told.
    pub(crate) fn typed(&self) -> Vec<String> {
        self.typed.lock().unwrap().clone()
    }

    pub(crate) fn requests(&self) -> Vec<EffectRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub(crate) fn clear_requests(&self) {
        self.requests.lock().unwrap().clear();
    }

    pub(crate) fn file(&self, path: &str) -> Option<String> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .map(|(b, _)| String::from_utf8_lossy(b).into_owned())
    }

    /// Replaces a file behind the tools' back (an "external" edit).
    pub(crate) fn put(&self, path: &str, content: &str) {
        let mtime = self.tick();
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), (content.as_bytes().to_vec(), mtime));
    }

    pub(crate) fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }

    fn tick(&self) -> i128 {
        let mut c = self.clock.lock().unwrap();
        *c += 1;
        *c
    }

    fn handle(&self, req: EffectRequest) -> EffectResponse {
        self.requests.lock().unwrap().push(req.clone());
        match req {
            EffectRequest::FsStat { path } => {
                let files = self.files.lock().unwrap();
                if let Some((bytes, mtime)) = files.get(&path) {
                    return EffectResponse::Stat {
                        exists: true,
                        kind: FileKind::File,
                        size: bytes.len() as u64,
                        mtime_ns: *mtime,
                        is_symlink: false,
                    };
                }
                let prefix = format!("{}/", path.trim_end_matches('/'));
                let is_dir = files.keys().any(|k| k.starts_with(&prefix));
                EffectResponse::Stat {
                    exists: is_dir,
                    kind: if is_dir { FileKind::Dir } else { FileKind::Other },
                    size: 0,
                    mtime_ns: 0,
                    is_symlink: false,
                }
            }
            EffectRequest::FsRead {
                path,
                max_bytes: _,
                if_hash_differs,
            } => {
                let files = self.files.lock().unwrap();
                match files.get(&path) {
                    Some((bytes, mtime)) => {
                        let hash = blake3::hash(bytes).to_hex().to_string();
                        if if_hash_differs.as_deref() == Some(hash.as_str()) {
                            return EffectResponse::NotModified {
                                hash,
                                mtime_ns: *mtime,
                            };
                        }
                        EffectResponse::Read {
                            content: FileContent::from_bytes(bytes.clone()),
                            hash,
                            size: bytes.len() as u64,
                            mtime_ns: *mtime,
                            truncated: false,
                        }
                    }
                    None => EffectResponse::Error {
                        code: EffectErrorCode::NotFound,
                        message: format!("{path}: No such file or directory (os error 2)"),
                    },
                }
            }
            EffectRequest::FsWrite {
                path,
                content,
                create_dirs: _,
                expect,
                approval: _,
            } => {
                let bytes = content.to_bytes().unwrap_or_default();
                let mut files = self.files.lock().unwrap();
                let current = files.get(&path).map(|(b, _)| b.clone());
                match (&expect, &current) {
                    (WriteExpectation::Absent, Some(_)) => {
                        return EffectResponse::Error {
                            code: EffectErrorCode::ExpectationFailed,
                            message: format!("{path}: expected file to be absent"),
                        };
                    }
                    (WriteExpectation::Hash(_), None) => {
                        return EffectResponse::Error {
                            code: EffectErrorCode::ExpectationFailed,
                            message: format!("{path}: expected existing content"),
                        };
                    }
                    (WriteExpectation::Hash(want), Some(cur)) => {
                        if &blake3::hash(cur).to_hex().to_string() != want {
                            return EffectResponse::Error {
                                code: EffectErrorCode::ExpectationFailed,
                                message: format!("{path}: content hash mismatch"),
                            };
                        }
                    }
                    _ => {}
                }
                let mtime = {
                    let mut c = self.clock.lock().unwrap();
                    *c += 1;
                    *c
                };
                let hash = blake3::hash(&bytes).to_hex().to_string();
                let size = bytes.len() as u64;
                files.insert(path, (bytes, mtime));
                EffectResponse::Written {
                    hash,
                    size,
                    mtime_ns: mtime,
                }
            }
            EffectRequest::Search {
                dir,
                pattern,
                max_matches,
            } => {
                let files = self.files.lock().unwrap();
                let prefix = format!("{}/", dir.trim_end_matches('/'));
                let mut matches = Vec::new();
                let mut truncated = false;
                'outer: for (path, (bytes, _)) in files.iter() {
                    let Some(rel) = path.strip_prefix(&prefix) else {
                        continue;
                    };
                    let text = String::from_utf8_lossy(bytes);
                    for (idx, line) in text.lines().enumerate() {
                        if line.contains(&pattern) {
                            if matches.len() as u64 >= max_matches {
                                truncated = true;
                                break 'outer;
                            }
                            matches.push(SearchHit {
                                path: rel.to_string(),
                                line_number: idx as u64 + 1,
                                line: line.to_string(),
                            });
                        }
                    }
                }
                EffectResponse::Search {
                    matches,
                    truncated,
                    used_ripgrep: false,
                }
            }
            EffectRequest::Exec { .. } => {
                let mut files = self.files.lock().unwrap();
                let mut handler = self.exec.lock().unwrap();
                match handler.as_mut() {
                    Some(h) => h(&req, &mut files),
                    None => EffectResponse::Exec {
                        exit_code: Some(0),
                        stdout: FileContent::Utf8(String::new()),
                        stderr: FileContent::Utf8(String::new()),
                        truncated: false,
                        timed_out: false,
                        cancelled: false,
                        pgid: Some(4242),
                    },
                }
            }
            EffectRequest::FsRealpath { path } => EffectResponse::Realpath { path: Some(path) },
            EffectRequest::Cancel { .. } => EffectResponse::Cancelled,
            EffectRequest::FolderOpen { .. } => self
                .folder_reply
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(EffectResponse::Error {
                    code: EffectErrorCode::Unsupported,
                    message: "recording effector".to_string(),
                }),
        }
    }
}

impl Effector for RecordingEffector {
    fn workspace_mode(&self) -> Option<String> {
        self.mode.lock().unwrap().clone()
    }

    fn host(&self) -> Option<HostInfo> {
        self.host.lock().unwrap().clone()
    }

    fn call<'a>(&'a self, req: EffectRequest) -> EffectFuture<'a> {
        Box::pin(async move { self.handle(req) })
    }

    fn opened_folders(&self) -> Vec<FolderEntry> {
        self.opened.lock().unwrap().clone()
    }

    fn note_user_text(&self, text: &str) {
        self.typed.lock().unwrap().push(text.to_string());
    }
}
