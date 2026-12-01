//! Host-effect types shared by the server-side effector and golem's executor (see
//! `docs/specs/EFFECTOR.md`). Plain data plus small helpers only.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Linux sandbox profile enforced by the host (`bwrap`/Landlock).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SandboxProfile {
    ReadOnly,
    WorktreeRwNetDisabled,
    NetDisabled,
    HostFull,
}

/// Returned by [`SandboxProfile::parse`] for an unrecognised profile name.
///
/// The message keeps the wording it had when this type lived in `agd-core`, so config
/// error text is unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownSandboxProfile(pub String);

impl fmt::Display for UnknownSandboxProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid policy configuration: unknown sandbox profile '{}'",
            self.0
        )
    }
}

impl std::error::Error for UnknownSandboxProfile {}

impl SandboxProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorktreeRwNetDisabled => "worktree_rw_net_disabled",
            Self::NetDisabled => "net_disabled",
            Self::HostFull => "host_full",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, UnknownSandboxProfile> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "read-only" => Ok(Self::ReadOnly),
            "worktree_rw_net_disabled"
            | "worktree-rw-net-disabled"
            | "worktree_rw"
            | "worktree-rw" => Ok(Self::WorktreeRwNetDisabled),
            "net_disabled" | "net-disabled" => Ok(Self::NetDisabled),
            "host_full" | "host-full" => Ok(Self::HostFull),
            other => Err(UnknownSandboxProfile(other.to_string())),
        }
    }
}

impl fmt::Display for SandboxProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for SandboxProfile {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SandboxProfile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Host Linux sandboxing capabilities discovered at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    pub bwrap_path: Option<PathBuf>,
    pub bwrap_available: bool,
    pub bwrap_error: Option<String>,
    pub landlock_lsm_enabled: bool,
    pub landlock_abi: Option<u32>,
}

/// Static description of the machine that executes effects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    /// Stable random id stored by the client.
    pub host_id: String,
    pub os: String,
    pub arch: String,
    /// Absolute.
    pub home: String,
    /// Absolute, canonical.
    pub workspace_root: String,
    pub temp_dir: String,
    pub sandbox: SandboxCapabilities,
    pub has_git: bool,
    pub has_rg: bool,
}

/// An opened folder as the mind is told about it: canonical path and the mode in force
/// (`readonly`, `auto` or `dangerzone`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderEntry {
    pub path: String,
    pub mode: String,
}

/// File or command-output bytes: `Utf8` whenever the bytes are valid UTF-8, else `Base64`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileContent {
    Utf8(String),
    Base64(String),
}

impl FileContent {
    /// `Utf8` if `bytes` is valid UTF-8, otherwise `Base64`.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(s) => Self::Utf8(s),
            Err(e) => Self::Base64(base64_encode(e.as_bytes())),
        }
    }

    /// Decodes to raw bytes; `Err` for malformed base64.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::Utf8(s) => Ok(s.as_bytes().to_vec()),
            Self::Base64(s) => base64_decode(s),
        }
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Decodes standard padded base64.
pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let last = bytes.len() / 4;
    for (i, quad) in bytes.chunks(4).enumerate() {
        let pad = quad.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && i + 1 != last) {
            return Err("invalid base64 padding".to_string());
        }
        let mut n: u32 = 0;
        for &b in &quad[..4 - pad] {
            let v = B64
                .iter()
                .position(|&c| c == b)
                .ok_or_else(|| "invalid base64 character".to_string())?;
            n = (n << 6) | v as u32;
        }
        n <<= 6 * pad as u32;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

/// Precondition checked immediately before an atomic write replaces the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteExpectation {
    Any,
    /// The file must not exist.
    Absent,
    /// blake3 hex of the current content.
    Hash(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Dir,
    /// Anything else, including a path that does not exist.
    Other,
}

/// What `SandboxCommandSpec` carries beyond program/args/cwd/profile/env.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxOpts {
    /// Writable directory for `worktree_rw_net_disabled`.
    pub worktree_dir: Option<String>,
    /// Overrides `HOME` when resolving credential paths to hide.
    pub home_dir: Option<String>,
    /// Credential paths explicitly exempted from hiding.
    pub exempt_credential_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectErrorCode {
    NotFound,
    PermissionDenied,
    IsDirectory,
    TooLarge,
    ExpectationFailed,
    SandboxUnavailable,
    SpawnFailed,
    DeniedByGuard,
    DeniedByUser,
    Unsupported,
    Io,
}

/// One match of a live code search. `path` is relative to the searched directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub path: String,
    pub line_number: u64,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EffectRequest {
    FsStat {
        path: String,
    },
    FsRead {
        path: String,
        max_bytes: u64,
        if_hash_differs: Option<String>,
    },
    FsWrite {
        path: String,
        content: FileContent,
        create_dirs: bool,
        expect: WriteExpectation,
        approval: Option<String>,
    },
    Search {
        dir: String,
        pattern: String,
        max_matches: u64,
    },
    Exec {
        argv: Vec<String>,
        cwd: String,
        stdin: Option<FileContent>,
        env: Vec<(String, String)>,
        timeout_ms: u64,
        max_output_bytes: u64,
        sandbox: SandboxProfile,
        sandbox_opts: SandboxOpts,
        approval: Option<String>,
        /// Names of secrets the command wants as environment variables. The executing side's
        /// permission engine decides and injects them; values never travel. Absent when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        secrets: Vec<String>,
    },
    Cancel {
        op_id: u64,
    },
    /// Resolve symlinks on the nearest existing ancestor of `path`.
    FsRealpath {
        path: String,
    },
    /// Open another folder for the agent to work within (`folder_open`). `path` is absolute (the
    /// mind's `~` already expanded); the executing side resolves symlinks itself and decides.
    /// `user_named` is the server's claim that the user typed this path to the mind: only a
    /// claim, the executing side confirms it against what its own user typed.
    FolderOpen {
        path: String,
        #[serde(default)]
        user_named: bool,
        /// Set when the server opens the folder on its own because a tool call refers to a
        /// path the user typed (no `folder_open` call by the mind). The executing side then
        /// opens it only when its own record of the user's typing covers it, and never asks a
        /// question about it: when it does not, the request is simply refused.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        implicit: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "res", rename_all = "snake_case")]
pub enum EffectResponse {
    Stat {
        exists: bool,
        kind: FileKind,
        size: u64,
        #[serde(with = "mtime_ns")]
        mtime_ns: i128,
        is_symlink: bool,
    },
    Read {
        content: FileContent,
        hash: String,
        size: u64,
        #[serde(with = "mtime_ns")]
        mtime_ns: i128,
        truncated: bool,
    },
    NotModified {
        hash: String,
        #[serde(with = "mtime_ns")]
        mtime_ns: i128,
    },
    Written {
        hash: String,
        size: u64,
        #[serde(with = "mtime_ns")]
        mtime_ns: i128,
    },
    Search {
        matches: Vec<SearchHit>,
        truncated: bool,
        used_ripgrep: bool,
    },
    Exec {
        exit_code: Option<i32>,
        stdout: FileContent,
        stderr: FileContent,
        truncated: bool,
        timed_out: bool,
        cancelled: bool,
        pgid: Option<u32>,
    },
    Cancelled,
    /// Answer to [`EffectRequest::FsRealpath`]: the canonical form, or `None` when no ancestor
    /// of the path can be resolved.
    Realpath {
        path: Option<String>,
    },
    /// Answer to [`EffectRequest::FolderOpen`]: the folder (canonical), a capped listing of its
    /// top-level entries (directories end in `/`) and every folder now open besides the
    /// workspace.
    Folder {
        path: String,
        entries: Vec<String>,
        entries_truncated: bool,
        opened: Vec<FolderEntry>,
    },
    Error {
        code: EffectErrorCode,
        message: String,
    },
}

/// `mtime_ns` is an `i128` in Rust but travels as a JSON integer in `i64` range (nanoseconds
/// until the year 2262; out-of-range values saturate). serde cannot carry `i128` through the
/// buffered representation used by internally tagged enums.
mod mtime_ns {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &i128, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_i64(i64::try_from(*v).unwrap_or(if *v < 0 { i64::MIN } else { i64::MAX }))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i128, D::Error> {
        i64::deserialize(d).map(i128::from)
    }
}
