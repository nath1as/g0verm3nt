//! The undo journal: the previous content of a file, saved before a write or delete.
//!
//! Layout under `$XDG_STATE_HOME/golem/undo/`: `index` (one line per entry, tab-separated:
//! `id time kind existed mode size path`, the path percent-encoded) and `<id>.bin` (the previous
//! content). Entries are kept 14 days or 1 GB, oldest evicted first. The directory is `0700`,
//! its files `0600`, and it is on the refused-paths list for the mind.
//!
//! Restoring puts back content, existence and permission bits exactly. A restore consumes its
//! entry but is itself journalled first (kind `restore`: the file's state just before the
//! restore), so undo is undoable: `undo` twice puts the change back. `<id>.after` holds a
//! fingerprint (size and modification time) of the file as the journalled change left it, which
//! lets [`Journal::drift`] tell that the file changed since.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::util::{
    atomic_write_private, ensure_private_dir, now_secs, percent_decode, percent_encode,
};

/// What the change being journalled is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Write,
    Delete,
    /// The state a restore replaced (so the restore can be undone).
    Restore,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Write => "write",
            ChangeKind::Delete => "delete",
            ChangeKind::Restore => "restore",
        }
    }
}

/// Retention limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalLimits {
    pub max_age_secs: u64,
    pub max_bytes: u64,
}

impl Default for JournalLimits {
    fn default() -> Self {
        Self {
            max_age_secs: 14 * 24 * 3600,
            max_bytes: 1 << 30,
        }
    }
}

/// Whether a file changed since a journalled change left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drift {
    Unchanged,
    Changed,
    /// The change was never sealed (golem stopped in between, or an older journal).
    Unknown,
}

/// The result of [`Journal::restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// The journal entry that was restored (and consumed).
    pub entry: JournalEntry,
    /// The file had changed since the journalled write.
    pub changed_since: bool,
    /// The new entry holding the state the restore replaced (restoring it redoes the change).
    pub undo_id: Option<u64>,
}

/// One entry, for a UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalEntry {
    pub id: u64,
    /// Unix seconds.
    pub time: u64,
    pub path: PathBuf,
    pub kind: ChangeKind,
    /// Whether the file existed before the change (a write that created it has `false`).
    pub existed: bool,
    /// Size of the saved previous content.
    pub size: u64,
    pub mode: u32,
}

#[derive(Debug)]
pub enum JournalError {
    Io(std::io::Error),
    /// The path is a directory or not a regular file.
    NotAFile(PathBuf),
    /// The file is larger than a quarter of the journal's size limit.
    TooLarge(PathBuf),
    NoSuchEntry(u64),
    Corrupt(String),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JournalError::Io(e) => write!(f, "undo journal: {e}"),
            JournalError::NotAFile(p) => {
                write!(f, "undo journal: {} is not a regular file", p.display())
            }
            JournalError::TooLarge(p) => {
                write!(f, "undo journal: {} is too large to journal", p.display())
            }
            JournalError::NoSuchEntry(id) => write!(f, "undo journal: no entry {id}"),
            JournalError::Corrupt(m) => write!(f, "undo journal: {m}"),
        }
    }
}

impl std::error::Error for JournalError {}

impl From<std::io::Error> for JournalError {
    fn from(e: std::io::Error) -> Self {
        JournalError::Io(e)
    }
}

/// Handle to the journal directory. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Journal {
    dir: PathBuf,
    limits: JournalLimits,
}

impl Journal {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            limits: JournalLimits::default(),
        }
    }

    pub fn with_limits(mut self, limits: JournalLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index")
    }

    fn blob(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.bin"))
    }

    fn read_index(&self) -> Result<Vec<JournalEntry>, JournalError> {
        let text = match std::fs::read_to_string(self.index_path()) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let f: Vec<&str> = line.splitn(7, '\t').collect();
            let [id, time, kind, existed, mode, size, path] = f[..] else {
                return Err(JournalError::Corrupt(format!("bad index line {line:?}")));
            };
            let parse = || -> Option<JournalEntry> {
                Some(JournalEntry {
                    id: id.parse().ok()?,
                    time: time.parse().ok()?,
                    kind: match kind {
                        "write" => ChangeKind::Write,
                        "delete" => ChangeKind::Delete,
                        "restore" => ChangeKind::Restore,
                        _ => return None,
                    },
                    existed: existed == "1",
                    mode: u32::from_str_radix(mode, 8).ok()?,
                    size: size.parse().ok()?,
                    path: PathBuf::from(String::from_utf8(percent_decode(path)?).ok()?),
                })
            };
            out.push(
                parse().ok_or_else(|| JournalError::Corrupt(format!("bad index line {line:?}")))?,
            );
        }
        Ok(out)
    }

    fn write_index(&self, entries: &[JournalEntry]) -> Result<(), JournalError> {
        let mut text = String::new();
        for e in entries {
            text.push_str(&format!(
                "{}\t{}\t{}\t{}\t{:o}\t{}\t{}\n",
                e.id,
                e.time,
                e.kind.as_str(),
                u8::from(e.existed),
                e.mode,
                e.size,
                percent_encode(e.path.as_os_str().as_encoded_bytes(), true)
            ));
        }
        atomic_write_private(&self.index_path(), text.as_bytes())?;
        Ok(())
    }

    /// Entries, newest first.
    pub fn list(&self) -> Result<Vec<JournalEntry>, JournalError> {
        let mut v = self.read_index()?;
        v.reverse();
        Ok(v)
    }

    /// Saves the current state of `path` before a change. Call this before the write or delete
    /// and refuse the change when it fails: an unjournalled change cannot be undone.
    pub fn record(&self, path: &Path, kind: ChangeKind) -> Result<u64, JournalError> {
        self.record_at(path, kind, now_secs())
    }

    pub fn record_at(&self, path: &Path, kind: ChangeKind, now: u64) -> Result<u64, JournalError> {
        ensure_private_dir(&self.dir)?;
        // Judge the file the change will really touch.
        let target = agd_effector::realpath_nearest(path).unwrap_or_else(|| path.to_path_buf());
        let (existed, content, mode) = match std::fs::metadata(&target) {
            Ok(m) if m.is_file() => {
                if m.len() > self.limits.max_bytes / 4 {
                    return Err(JournalError::TooLarge(target));
                }
                (true, std::fs::read(&target)?, m.mode() & 0o7777)
            }
            Ok(_) => return Err(JournalError::NotAFile(target)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, Vec::new(), 0o644),
            Err(e) => return Err(e.into()),
        };
        let mut entries = self.read_index()?;
        let id = entries.iter().map(|e| e.id).max().unwrap_or(0) + 1;
        if existed {
            atomic_write_private(&self.blob(id), &content)?;
        }
        entries.push(JournalEntry {
            id,
            time: now,
            path: target,
            kind,
            existed,
            size: content.len() as u64,
            mode,
        });
        self.write_index(&entries)?;
        self.prune_at(now)?;
        Ok(id)
    }

    fn after_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.after"))
    }

    /// The fingerprint of whatever is at `path` now.
    fn fingerprint(path: &Path) -> String {
        let target = agd_effector::realpath_nearest(path).unwrap_or_else(|| path.to_path_buf());
        match std::fs::metadata(&target) {
            Ok(m) if m.is_file() => {
                format!("{} {}", m.len(), m.mtime_nsec() + m.mtime() * 1_000_000_000)
            }
            _ => "absent".to_string(),
        }
    }

    /// Records the state `path` is in after the journalled change `id` was made. Call it once
    /// the write or delete has finished; without it [`Journal::drift`] answers `Unknown`.
    pub fn seal(&self, id: u64, path: &Path) {
        let _ = atomic_write_private(&self.after_path(id), Self::fingerprint(path).as_bytes());
    }

    /// Whether the file changed since the journalled change `id` left it.
    pub fn drift(&self, id: u64) -> Result<Drift, JournalError> {
        let entry = self
            .read_index()?
            .into_iter()
            .find(|e| e.id == id)
            .ok_or(JournalError::NoSuchEntry(id))?;
        Ok(self.drift_of(&entry))
    }

    fn drift_of(&self, entry: &JournalEntry) -> Drift {
        match std::fs::read_to_string(self.after_path(entry.id)) {
            Ok(sealed) if sealed == Self::fingerprint(&entry.path) => Drift::Unchanged,
            Ok(_) => Drift::Changed,
            Err(_) => Drift::Unknown,
        }
    }

    /// Restores entry `id` exactly (content, existence, permission bits) and drops the entry.
    /// The file's current state is journalled first (a new entry, `Restored::undo_id`), so the
    /// restore itself can be undone; when that cannot be done nothing is restored.
    /// `changed_since` reports that the file differs from what the journalled change left: a UI
    /// should have confirmed (see [`Journal::drift`]).
    pub fn restore(&self, id: u64) -> Result<Restored, JournalError> {
        let entries = self.read_index()?;
        let entry = entries
            .iter()
            .find(|e| e.id == id)
            .cloned()
            .ok_or(JournalError::NoSuchEntry(id))?;
        let content = if entry.existed {
            Some(std::fs::read(self.blob(id))?)
        } else {
            None
        };
        let changed_since = self.drift_of(&entry) == Drift::Changed;
        let undo_id = self.record(&entry.path, ChangeKind::Restore)?;
        match &content {
            Some(content) => {
                if let Some(parent) = entry.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                write_exact(&entry.path, content, entry.mode)?;
            }
            None => match std::fs::remove_file(&entry.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            },
        }
        let mut entries = self.read_index()?;
        entries.retain(|e| e.id != id);
        self.write_index(&entries)?;
        let _ = std::fs::remove_file(self.blob(id));
        let _ = std::fs::remove_file(self.after_path(id));
        self.seal(undo_id, &entry.path);
        Ok(Restored {
            entry,
            changed_since,
            undo_id: Some(undo_id),
        })
    }

    /// Restores the most recent change.
    pub fn restore_last(&self) -> Result<Restored, JournalError> {
        let id = self
            .read_index()?
            .last()
            .map(|e| e.id)
            .ok_or(JournalError::NoSuchEntry(0))?;
        self.restore(id)
    }

    /// Applies the limits: drops entries older than the age limit, then the oldest until the
    /// saved content fits the size limit.
    pub fn prune_at(&self, now: u64) -> Result<usize, JournalError> {
        let mut entries = self.read_index()?;
        let before = entries.len();
        entries.retain(|e| {
            let keep = now.saturating_sub(e.time) <= self.limits.max_age_secs;
            if !keep {
                let _ = std::fs::remove_file(self.blob(e.id));
                let _ = std::fs::remove_file(self.after_path(e.id));
            }
            keep
        });
        let mut total: u64 = entries.iter().map(|e| e.size).sum();
        while total > self.limits.max_bytes && !entries.is_empty() {
            let gone = entries.remove(0);
            total -= gone.size;
            let _ = std::fs::remove_file(self.blob(gone.id));
            let _ = std::fs::remove_file(self.after_path(gone.id));
        }
        let removed = before - entries.len();
        if removed > 0 {
            self.write_index(&entries)?;
        }
        Ok(removed)
    }

    pub fn prune(&self) -> Result<usize, JournalError> {
        self.prune_at(now_secs())
    }

    /// Journals, then deletes `path` (the delete path of the file operations).
    pub fn remove_file_journalled(&self, path: &Path) -> Result<(), JournalError> {
        let id = self.record(path, ChangeKind::Delete)?;
        std::fs::remove_file(path)?;
        self.seal(id, path);
        Ok(())
    }
}

fn write_exact(path: &Path, content: &[u8], mode: u32) -> std::io::Result<()> {
    // Replace through a temp file so a crash never leaves a half-restored file.
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".golem-restore.{}", std::process::id()));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}
