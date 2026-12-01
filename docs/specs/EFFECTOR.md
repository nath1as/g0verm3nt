# Effector: the mind's hands (plan phase 3)

*Spec for implementation. Based on an inventory of every host effect in the daemon (2026-12-01). Read `docs/GOLEM-HOSTED-PLAN.md` sections 1 and 7 and `docs/specs/PROTOCOL-V1.md` first.*

## 1. What this is

Today the daemon reads and writes files and runs commands directly on the machine it runs on. For the hosted service those effects must happen on the **user's** machine, inside golem, while every decision stays on the server.

The design has one rule: **there is exactly one implementation of host effects**, a small crate that both sides use.

```text
            server side (private)                         public side (golem/)
┌────────────────────────────────────────┐        ┌─────────────────────────────────┐
│ tools, edit logic, elision, policy,    │        │ agd-effector                    │
│ approvals, receipts, taint             │        │   Host: fs ops, search, exec    │
│        │                               │        │   with sandbox, cancel          │
│   trait Effector                       │        └──────────┬──────────────────────┘
│     ├─ LocalEffector ──────────────────┼── in-process ─────┤
│     └─ RemoteEffector ── sreq/cres ────┼── over the wire ──┤ golem executor + guard
└────────────────────────────────────────┘                   └─ (user's machine)
```

- A local daemon uses `LocalEffector`: the same `Host` code, called in-process. Behaviour is unchanged.
- A hosted daemon uses `RemoteEffector`: the same requests, sent to golem, which runs them through the same `Host` after its own guard has allowed them.

What stays private: tool semantics (hashline edits, patch validation, folding, residual reads, diff tracking, elision, redaction), policy, approvals, taint, receipts. What becomes public: primitive file operations, the search invocation, and the sandbox wrapper for commands.

## 2. Operations

Types live in `agd-proto` (module `effect`). All are plain data.

```rust
pub struct HostInfo {
    pub host_id: String,          // stable random id stored by the client
    pub os: String, pub arch: String,
    pub home: String,             // absolute
    pub workspace_root: String,   // absolute, canonical
    pub temp_dir: String,
    pub sandbox: SandboxCapabilities,   // moved from sandbox.rs
    pub has_git: bool, pub has_rg: bool,
}

pub enum EffectRequest {
    FsStat  { path: String },
    FsRead  { path: String, max_bytes: u64, if_hash_differs: Option<String> },
    FsWrite { path: String, content: FileContent, create_dirs: bool,
              expect: WriteExpectation, approval: Option<String> },
    Search  { dir: String, /* the current parameters of worktree.rs live_search */ },
    Exec    { argv: Vec<String>, cwd: String, stdin: Option<FileContent>,
              env: Vec<(String, String)>, timeout_ms: u64, max_output_bytes: u64,
              sandbox: SandboxProfile, sandbox_opts: SandboxOpts, approval: Option<String> },
    Cancel  { op_id: u64 },
}

pub enum FileContent { Utf8(String), Base64(String) }      // Utf8 whenever the bytes are valid UTF-8
pub enum WriteExpectation { Any, Absent, Hash(String) }    // blake3 hex of the current content

pub enum EffectResponse {
    Stat    { exists: bool, kind: FileKind, size: u64, mtime_ns: i128, is_symlink: bool },
    Read    { content: FileContent, hash: String, size: u64, mtime_ns: i128, truncated: bool },
    NotModified { hash: String, mtime_ns: i128 },
    Written { hash: String, size: u64, mtime_ns: i128 },
    Search  { /* the current result shape of live_search */ },
    Exec    { exit_code: Option<i32>, stdout: FileContent, stderr: FileContent,
              truncated: bool, timed_out: bool, cancelled: bool, pgid: Option<u32> },
    Cancelled,
    Error   { code: EffectErrorCode, message: String },
}

pub enum EffectErrorCode { NotFound, PermissionDenied, IsDirectory, TooLarge, ExpectationFailed,
    SandboxUnavailable, SpawnFailed, DeniedByGuard, DeniedByUser, Unsupported, Io }
```

Rules:

- `op_id` is the id of the request that carries the operation (the `sreq` id remotely; a local counter in-process). `Cancel` names the op to stop and kills its process group.
- `FsWrite` is **atomic**: write a temporary file in the same directory, then rename. (Today's write is not atomic; this is an intended improvement.) `expect` is checked immediately before the rename.
- `FsRead` with `if_hash_differs` returns `NotModified` when the content hash matches. `hash` is blake3 of the full content, the same value `FileFingerprint::from_bytes` produces.
- `Exec` keeps today's semantics from `SandboxedRunner`: clean environment with the allowlist plus `env`, own process group, bounded output, timeout then `SIGKILL` of the group, credential hiding, and the four sandbox profiles. Output is buffered, as today. `sandbox_opts` carries what `SandboxCommandSpec` carries now (worktree directory, home directory, exempt credential paths).
- `git apply`, `rg` and other fixed programs are ordinary `Exec` or `Search` operations. There is no separate git operation.
- Paths are strings interpreted on the executing host. `~` is expanded by the **server-side** tool code using `HostInfo.home`, so every request carries an absolute path.

### As built in E1a
- JSON tags: `EffectRequest` is tagged with `"op"`, `EffectResponse` with `"res"`; the small enums (`FileContent`, `WriteExpectation`) are externally tagged, for example `{"utf8":"…"}`.
- `mtime_ns` is an `i64` on the wire.
- A read larger than `max_bytes` is truncated (on a character boundary for UTF-8) with `truncated: true`; the hash still covers the whole file. `TooLarge` is unused.
- `Exec` reports the process-group id only in its final response. The typed `Host::run` underneath also reports it right after spawn, which the local receipt code uses.
- Writing to a symlink writes through it and keeps the link; an existing file's mode is preserved.

### As built in E1b, and one addition for E2
- The trait has two provided methods beyond `host` and `call`: `exec_observed` (reports the process-group id at spawn when the effector is local; a remote effector reports it when the command finishes) and `canonicalize_nearest`.
- **E2 adds a real operation for the second:** `FsRealpath { path }` → `Realpath { path: Option<String> }`, resolving symlinks on the nearest existing ancestor. The server-side checks that refuse a symlink leading to a credential path must work over a remote effector as well; golem's guard is a second line, not a replacement. `RemoteEffector` implements `canonicalize_nearest` with it. Guard rule: same as `FsStat`.
- `fs_write` and `fs_edit_hashline` pass `WriteExpectation` (`Absent` or the hash they read), so a file changed underneath them is reported instead of overwritten.

## 3. Crate `agd-effector` (in `golem/crates/`)

- Depends on `agd-proto`, `tokio`, `libc`, `blake3`, `walkdir`, and whatever `sandbox.rs` already needs. No server crates. The golem dependency gate allows it.
- Contains `Host`, with `Host::probe(workspace_root) -> Host`, `host.info() -> &HostInfo`, and `async fn execute(&self, op_id: u64, req: EffectRequest) -> EffectResponse`. `Cancel` is handled by a registry of running ops inside `Host`.
- Receives, by **moving** existing code:
  - from `crates/agd-runtime/src/sandbox.rs`: capability probing, `SandboxCommandSpec`/`BuiltCommand`, `build_sandboxed_command`, clean-environment and credential-hiding logic, process-group kill, the bounded-output run loop;
  - from `worktree.rs`: `live_search` (ripgrep with the walkdir fallback) and `find_executable_in_path`;
  - the file primitives now inlined in `tools.rs`.
- `SandboxProfile` and `SandboxCapabilities` move to `agd-proto`; `agd-core` and `agd-runtime` re-export them.
- **Receipts do not move.** `run_with_receipt*` is split: the process run goes to `Host`; the `Planned`/`Observed`/`Indeterminate` wrapping stays in `agd-runtime` and calls the effector.

## 4. Server side: `Effector`

In `agd-runtime` (new module `effector.rs`):

```rust
pub trait Effector: Send + Sync {
    fn host(&self) -> Option<HostInfo>;                  // None: no host attached
    fn call<'a>(&'a self, req: EffectRequest) -> EffectFuture<'a>;   // boxed future, like EngineFuture
}
```

- Typed helpers (`fs_read`, `fs_write`, `exec`, …) are free functions or an extension trait over `call`, returning `Result<T, EffectError>`.
- **Dropping the future of a running `Exec` cancels it** (today's `PgidDropGuard` behaviour). `LocalEffector` gets this from `Host`; `RemoteEffector` sends `Cancel` from a drop guard.
- `LocalEffector` wraps an `Arc<Host>`.
- **Everything in this list goes through the effector** and no longer calls `tokio::fs`, `std::fs` or `Command` directly:
  - `tools.rs`: `fs_read`, `fs_write`, `fs_edit_hashline`, `apply_patch` (including its `git apply`), `search_code`, `bash`, `verify_cmd`, `prehydrate_paths`, `read_live_fingerprint`, the `project_id` computation;
  - `daemon.rs`: `compute_live_file_fingerprint` and the drift scan (which also stops being a blocking read inside an async task);
  - `worktree.rs`: `git_common_dir_id` and repo-root discovery used for the project shard id.
- **Workspace root and home come from `effector.host()`**, not from a field fixed at construction. When the attached host's `(host_id, workspace_root)` differs from the previous one, clear the residual read cache and the diff tracker baseline.
- With no host attached, a tool that needs one returns a normal tool error: `no client is attached to run tools on your machine`. The turn continues.

**Not routed in this phase** (see section 8): worktree subagents and `preview_edit`, desktop control, stdio MCP servers, hooks. Daemon-own state (store, config, sockets, locks, the curl body file, the JSONL mirror) is not an effect and stays as it is.

## 5. Wire protocol additions

- Capability string `effector.v1`, in the client's `Hello` (new optional field `capabilities: Vec<String>` on `Hello`) and in the server's `Welcome` when the daemon runs in client-effector mode.
- New request `EffectorAttach { host: HostInfo }` → `Ack`. One effector client per Continuum; a new attach replaces the old one, whose pending operations fail with `Disconnected`.
- `sreq` body: `{"kind":"effect","op":<EffectRequest>}`. `cres` body: `{"kind":"effect","result":<EffectResponse>}`. `Cancel` is sent as an `sreq` and answered with `Cancelled`.
- The server keeps, per effector connection, a map from `sreq` id to a waiting caller. On disconnect every waiter gets `EffectError::Disconnected`, and the tool's receipt becomes `Indeterminate`.
- Operations multiplex freely; a parallel tool batch produces parallel `sreq`s.
- Receipts: the shell receipt's `Planned` state records the op id; the pgid is filled in from the response.

Daemon config: `effector = "local"` (default) or `"client"`. In `"client"` mode `LocalEffector` is never constructed.

## 6. Golem: executor and guard

Golem answers `effect` requests with `Host`, after a **guard** that the server cannot bypass. The guard exists so that a compromised or buggy server cannot act freely on the user's machine.

Guard decisions are `Allow`, `Ask` (prompt the user in the TUI) or `Deny`. Paths are judged after resolving symlinks on the nearest existing ancestor.

| Operation | Default decision |
|---|---|
| `FsStat`, `FsRead`, `Search` inside the workspace root | Allow |
| Same, outside the root | Ask |
| Any file operation on a credential path (`~/.ssh`, `~/.aws`, `~/.gnupg`, `.env*`, golem's own config directory, and the list moved from `sandbox.rs`) | Deny |
| `FsWrite` inside the root, except under `.git/` | Allow |
| `FsWrite` under `.git/`, or outside the root | Ask |
| `Exec` with a sandbox profile that disables network and confines writes to the workspace, when the host can enforce it | Allow |
| `Exec` with `HostFull`, with network, or when the sandbox is unavailable | Ask |
| `Cancel` | Allow |

- **One prompt, not two.** When the server's policy asks for approval, golem shows it (as today) and the user answers with `/approve`. Golem remembers each approval it sent, with the category and target it displayed. An operation that carries `approval: Some(id)` and whose command or path equals the remembered target is allowed without a second prompt. An approval id golem never sent is ignored.
- The guard never weakens a request: it runs the sandbox profile asked for or refuses.
- A denied or refused operation returns `DeniedByGuard` or `DeniedByUser`; the model sees a tool error.
- Local settings in `$XDG_CONFIG_HOME/golem/guard.toml`: extra allowed roots; `exec = "sandboxed" | "ask" | "trust"` (default `sandboxed`, the table above; `ask` prompts for every command; `trust` allows every command); remembered "always allow this command in this workspace" rules.
- Without a terminal to prompt on (`--once`), `Ask` becomes `Deny`.
- Golem's `--workspace DIR` flag sets the root; default is the current directory.

## 7. Work split and acceptance

Each is one commit with both workspaces building without warnings and all tests passing.

### E1a. `agd-effector` crate and types (pure refactor) — Sonnet
Move the code listed in section 3; add the types in section 2; `Host::execute` for every operation; `agd-runtime` re-exports moved names and uses `Host` inside `SandboxedRunner` so nothing else changes.
- Existing tests pass unchanged (those that moved with their code pass in the new crate).
- New `Host` tests: atomic write leaves no temp file and never a partial file; `expect: Hash` mismatch and `Absent` on an existing file fail with `ExpectationFailed`; `if_hash_differs` returns `NotModified`; non-UTF-8 content round-trips as `Base64`; `Exec` timeout kills the whole process group; `Cancel` stops a running command; output is bounded.
- `golem/tools/check_golem_deps.sh` passes with the new crate allowed.

### E1b. `Effector` trait and `LocalEffector` (pure refactor) — Sonnet, Fable review
Route everything in section 4's list.
- Existing tests and `tools/smoke/run.sh` pass unchanged.
- A test effector that records calls proves that `fs_read`, `fs_write`, `fs_edit_hashline`, `apply_patch`, `search_code`, `bash`, a `verify_cmd`, prehydration and the drift scan perform **no** direct host access: run each against a recording effector backed by an in-memory file map and assert the results.
- `grep` shows no `tokio::fs`, `std::fs` or `Command::new` left in `tools.rs` outside tests.

### E2. Remote effector, golem executor and guard — Sonnet, Fable review
Sections 5 and 6, plus `effector = "client"`.
- End to end over a real socket: a daemon in client mode with a scripted model that calls `fs_write`, `fs_read` and `bash`; golem attached with a temp workspace. All file changes appear in golem's workspace; the daemon's own directory is untouched; the daemon process spawns no child (assert via a `Host` that panics if constructed in client mode).
- Guard table: one test per row; a symlink inside the root pointing outside is treated as outside; an approval id golem did not send does not unlock anything; a remembered approval unlocks exactly its own target.
- Disconnect during a running `Exec`: the command is killed on the client, the server's receipt is `Indeterminate`, and the next turn is wire-valid.
- No host attached: tools return the "no client is attached" error and the turn completes.
- `tools/smoke/run.sh` gains a client-effector scenario.

### E3. Hosted profile — Sonnet
In client mode, tools and features that are not routed (section 8) are not registered and not advertised: `preview_edit`, coder-role worktrees, `computer_use`, stdio MCP servers, hooks.
- The tool list sent to the model in client mode contains none of them; `Welcome.capabilities` reflects it.

### Later
- **E4** efficiency: hash-conditional reads from the residual cache, batching a parallel tool slice into one frame, frame compression.
- **E5** worktrees and `preview_edit` on top of the effector (`WorktreeManager` using `Exec` and file operations; temp directories on the host).
- **E6** long-lived processes (stdio MCP) and desktop control through the client.
- Streaming command output and interrupt on steer belong to chunk C8.

## 8. Known limits accepted for now

- Hosted minds have no worktree subagents, no edit preview, no desktop control, no stdio MCP and no hooks until E5 and E6.
- A hosted mind can act on files only while a golem is attached.
- The guard's lists (credential paths, sandbox arguments) are visible in golem's source. They contain nothing about how the mind works.
- File content and command output travel to the server and are stored there; that is inherent to a hosted mind and is covered in the privacy draft.

### Found in review of E2 (2026-12-01)
- **Fixed:** an approval or an "always" rule covers the command text only. A request that sets environment variables, or whose working directory is outside the workspace, is asked about separately and is never unlocked by an earlier answer.
- **Closed in E2b:** unprompted commands now run with the home directory, other homes, `/run`, `/mnt`, `/media`, `/srv`, `/var/tmp` and a few system stores hidden, in their own process and IPC namespaces, with only the workspace (read-write) and the `sandbox_read` tool directories (read-only) visible. What stays readable: system directories such as `/usr`, `/etc`, `/opt`, the rest of `/var`, and whatever lies inside the `sandbox_read` directories apart from known credential files. Original finding:
- **(E2b, original text)** the sandbox profile that runs commands without a prompt blocks the network and confines writes, but it can still **read** most of the user's files (everything except the hidden credential paths), and the output goes back to the server. A compromised server could therefore read files outside the workspace through a sandboxed command without a prompt. E2b: for unprompted commands, hide the home directory by default and bind only the workspace plus a configurable list of read-only tool directories (`~/.cargo`, `~/.rustup`, and similar); anything needing more is asked about.
- **Accepted:** the guard resolves a path before the host opens it, so a local process that swaps a symlink in between can slip past. This needs local access to the machine.
- **Accepted:** a write inside the workspace can change files that are later executed outside the sandbox (build scripts, editor tasks). This is inherent to an agent that edits code; `.git/` and `.env*` are protected.
- A long command is shown truncated with `...` in the prompt; the inspector shows it in full.

## 9. Notes for the implementer

- Where this spec and the code disagree on a detail, stop and report rather than inventing.
- Do not change tool behaviour visible to the model in E1a or E1b, except that writes become atomic.
- Keep `agd-proto` free of logic beyond small data helpers.
