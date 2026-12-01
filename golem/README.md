# golem

golem is the terminal client for agathodaemon. This folder is self-contained
(its own Cargo workspace) and holds only the wire protocol (`agd-proto`), the
client transport (`agd-client`) and the TUI (`golem`).

Build and test (from this directory):

    cargo build --offline
    cargo test --offline --workspace
    bash tools/check_golem_deps.sh   # dependency/self-containment gate
