# agathodaemon

A lean, personal, computer-wide AI **Continuum** harness in Rust, built on [`aexistence`](../aeXistence) (`cnt` → `aex`).

Instead of disposable, project-bound chat sessions, **`agathodaemon`** runs a single always-on local daemon (`agathodaemond`) backed by `aexistence`'s **Present / History / Future** ontology:

- **Present** = fluid working context composed dynamically from mounted project, topic, external, and subagent/swarm shards (disk + `.git` remain the source of truth for live repo files).
- **History** = immutable, lossless, content-addressed record of everything that ever happened.
- **Future** = open reusable deterministic derivations tracked via `standing` (`given` / `current` / `stale`).
- **Cache-Aware Materializer (`Resolve`)** = projects the fluid `Present` into frozen `tools[]` + Tier 0 frozen core → Tier 1 time-pinned mounted shards → Tier 2 epoch-immutable append-only tail with rolling BP 3 and 3-trigger rebasing, minimizing both raw tokens and billed KV-cache cost (**7.06× cheaper** than linear transcript / naive fluid context on `agd bench`).
- **Providers (`agd-providers`)** = 4 clean streaming wire dialects covering Anthropic, OpenAI (`/v1/responses`), Gemini, Synthetic (`Kimi`, `DeepSeek`, `GLM`, `syn:*`), and Local (`llama.cpp`, `vLLM`, `SGLang`, `Ollama`, `Exo`) with slot-0 pinning (`MultiSlot`) and fail-fast single-slot guards.
- **Generic Extension Surface** = configurable lifecycle hooks (`Wake`, `PreTurn`, pure `Stop` vetoes, `PostYield`, `Sleep` + crash-safe epoch-rotated JSONL mirror), lock-free `agd infer --no-hooks` (`AGD_NO_HOOKS=1`), and durable scheduled `Intention`s with zero-token-cost Rest.
- **Protected Kernel & Computer Access** = declarative `policy.toml` capability rules, scoped `TaintLevel` attenuation + `/clean`, 3-tier precision secret redactor, fail-closed Linux `bwrap`/Landlock sandboxing, durable pre-dispatch receipts, `hashline`/`apply_patch`, speculative `preview_edit` in isolated `Future` worktrees, cross-epoch MinHash `shard_recall`, idle `Sleep` memory consolidation, `rg`+`git` dirty-aware worktrees + 3-way merge gate, JSON-RPC 2.0 stdio + Streamable HTTP MCP client (discovery digest pinning), and `computer-use-linux` AT-SPI desktop control with active-window allowlists.
- **Interface (`agd` / `agathodaemond`)** = `0600` Unix-socket daemon (`SO_PEERCRED` UID verified) + flicker-free differential ANSI 3-lane TUI (`Now` / `Next` / `Ambient` attention lanes, KV-cache sparkline, inspector drawer, slash command palette, `steer` / `followUp` queues) + CLI (`agd`) + containerized SWE-bench driver (`tools/swebench_smoke.py --mode agd`).

## Quick Start

```bash
# Run empirical A/B/C prefix-cache & billed-USD benchmark
cargo run -p agd-cli -- bench

# Start the Continuum daemon (backed natively by aexistence Store<StdDir> + LRU ShardPool)
cargo run -p agd-cli --bin agathodaemond

# Attach the 3-lane differential terminal UI (Ctrl-C detaches without stopping the daemon)
cargo run -p agd-cli -- tui

# Lock-free headless inference (safe to call from inside lifecycle hooks)
cargo run -p agd-cli -- infer --no-hooks --model sonnet "Summarize git diff"

# Query live Continuum status, shards, approvals, and USD cost ledger
cargo run -p agd-cli -- status
```

## Configuration & Data Paths (XDG)

- `~/.config/agathodaemon/config.toml` — Default model, token/USD budgets, provider endpoints & slot policies (`AGD_MODEL`, `AGD_LOCAL_URL`).
- `~/.config/agathodaemon/policy.toml` — Declarative capability rules, sandbox profiles, and desktop window-class allowlists.
- `~/.config/agathodaemon/hooks.toml` — Generic `Wake`, `PreTurn`, `Stop`, `PostYield`, and `Sleep` lifecycle hooks.
- `~/.config/agathodaemon/mcp.toml` — Deferred stdio MCP servers pinned via `McpPinRegistry`.
- `~/.local/share/agathodaemon/store/` — Continuum store directory + synchronized `mirror/` JSONL transcripts.
- `$XDG_RUNTIME_DIR/agathodaemon/daemon.sock` & `daemon.lock` — `0600` Unix socket & exclusive `flock` daemon lock.

## Documents

- [ARCHITECTURE.md](ARCHITECTURE.md) — Complete 5-crate Rust architecture (v3), Continuum data model, Cache-Aware Materializer, Wire State Machine, generic hook surface, kernel policy, and M0–M5 delivery roadmap.
- [docs/aexistence-requirements.md](docs/aexistence-requirements.md) — Universal library requirements brief (v3) for `/home/nathias/Code/aeXistence`.
- [docs/continuous-self.md](docs/continuous-self.md) — Reference design note on persistent rest, intentions, and core guards.
