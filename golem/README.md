# golem

golem is the terminal client for agathodaemon. This folder is self-contained
(its own Cargo workspace) and holds only the wire protocol (`agd-proto`), the
client transport (`agd-client`) and the TUI (`golem`).

Build and test (from this directory):

    cargo build --offline
    cargo test --offline --workspace
    bash tools/check_golem_deps.sh   # dependency/self-containment gate

## Using golem

### Local

Run `golem` while `agathodaemond` is running. It uses the default Unix socket
(`$XDG_RUNTIME_DIR/agathodaemon/daemon.sock`) if that exists; pass
`--socket PATH` for another one. `--once` renders one frame and exits. A build
without the default `hosted` feature (`cargo build -p golem --no-default-features`)
only supports this mode.

### Hosted

    golem login              # prints a code and URL, opens the browser, waits for approval
    golem whoami             # server and device id (never the token)
    golem --hosted           # connect to your hosted mind (also works with --once)
    golem logout             # delete local credentials

`golem login` takes `--server URL` (else `$GOLEM_SERVER`, else the default),
`--name NAME`, `--no-browser` and `--force` (replace existing credentials).
Credentials live in `$XDG_CONFIG_HOME/golem/credentials.json` (mode 0600).
`golem logout` only deletes them locally; revoke the device on the dashboard.

Without `--socket` or `--hosted`, golem uses the local socket if it exists,
otherwise hosted if you are logged in.

**Hosted minds are not live yet.** After logging in, `golem --hosted`
currently reports that hosting is not live (or that your account has no hosted
mind yet). Once the service goes live the same command will connect.

## What golem lets the mind do on your machine

The mind (the server) asks golem to read files, write files and run commands in
your workspace. golem's guard decides each request locally; the server cannot
change these rules.

| Request | What golem does |
| --- | --- |
| Read, stat or search inside the workspace | Allowed. |
| Read or search outside the workspace | Asks you. |
| Write inside the workspace | Allowed (inside `.git/` it asks you). |
| Write outside the workspace | Asks you. |
| `.env*` files, `~/.ssh`, `~/.aws`, other credential paths, golem's own config | Always refused. No approval, rule or mode unlocks them. |
| Run a command in the sandbox (no network, writes only in the workspace) | Allowed without asking, with your home directory hidden (below). |
| Any other command (no sandbox, network, env vars set, working directory outside the workspace) | Asks you. You can answer once or "always" for that exact command. |

**Home hiding.** A command that runs without asking sees your home directory
as empty, so a compromised server cannot read your files through it. It can
still write in the workspace and read system directories, the workspace, and
the read-only tool directories from `sandbox_read`. If such a command fails,
golem adds a line to its stderr saying so. A command you approved, an
"always" rule, or `exec = "trust"` runs as the server requested, with no home
hiding. If this machine has no working `bwrap`, those commands ask you instead.

**`$XDG_CONFIG_HOME/golem/guard.toml`** (default `~/.config/golem/guard.toml`;
unknown keys are an error):

- `roots = ["/abs/dir", ...]`: extra directories treated like the workspace for
  reads and writes. Inside the sandbox they are read-only unless they are the
  directory the command may write.
- `exec = "sandboxed" | "ask" | "trust"`: `sandboxed` (default) is the table above;
  `ask` asks for every command; `trust` runs every command as requested
  (credential working directories are still refused).
- `sandbox_read = ["~/.cargo", "/abs/path", ...]`: paths (absolute or `~/...`)
  an unprompted command can read although home is hidden. When the key is absent
  the default is `~/.cargo`, `~/.rustup`, `~/.gitconfig`, `~/.config/git`,
  `~/.local/bin`, `~/.local/share/{fnm,pnpm,mise}`, `~/.nvm`, `~/.pyenv`, `~/.bun`,
  `~/.deno`, `~/go`, `~/.npm`, `~/.cache/pip`, `~/.cache/uv`. Setting it replaces
  the list (`[]` means none). Credential paths are never bound, even if listed.
- `[[always]]` with `workspace` and `command` (or `argv`): a command you chose to
  always allow in that workspace. golem writes these when you answer "always".
