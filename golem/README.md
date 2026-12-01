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
