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

## Running with Synthetic

```bash
export SYNTHETIC_API_KEY=...          # or [providers.synthetic] api_key in config.toml,
                                      # or in golem's secrets file (below)
cargo build --offline && (cd golem && cargo build --offline)
target/debug/agd daemon               # default_model = synthetic:syn:small:text
target/debug/agd tui                  # or: golem/target/debug/golem
```

Model specs: `synthetic:<model>` sends `<model>` verbatim (`synthetic:hf:zai-org/GLM-5.3`,
`synthetic:syn:large:text`); bare `hf:...`, `syn:large:*` and `syn:small:*` work too. Short aliases:
`syn-large`, `syn-small`/`flash`, `kimi`, `glm`, `deepseek`. The live model list is
`GET https://api.synthetic.new/openai/v1/models`. The daemon prints `agd: warning: ...` to stderr at
startup if `default_model` is unknown or lacks an API key, or if config.toml has an unknown
`[providers.<name>]` section.

The key can also live in golem's secrets file, so one place holds the model key and the secrets
your commands use:

```bash
echo "$SYNTHETIC_API_KEY" | golem secret set SYNTHETIC_API_KEY --provider synthetic
```

A local daemon reads a secret marked `provider = "<id>"` as that provider's key (shown as
`secrets file` by `golem provider list`): below a key entered with `/provider add` (the vault),
above `config.toml` and the environment. It picks the key up at start and when the file changes.
A daemon with `effector = "client"` never reads it (the file is on another machine).

## Verifying the savings: `agd eval`

The figures from `agd bench` and `/agatho` are a simulation and an estimate. `agd eval` is the experiment that can support or refute "X% cheaper with no drop in quality": the same model, tools and tasks, real provider calls, two arms (agathodaemon as it runs, and a plain append-only loop), each task decided by a check command, repeated, with bootstrap intervals and a fixed claim rule. It spends real tokens, so it prints an estimate first and asks.

```bash
agd eval self-test                                   # no provider calls: reference solutions + the whole pipeline against a scripted model
agd eval --dry-run --budgets 100,50,25 --repeats 3   # the plan and a cost estimate; nothing is called
SYNTHETIC_API_KEY=... agd eval --repeats 3 --max-usd 1   # a real run (asks for confirmation unless --yes)
```

The result goes to `eval/results/<timestamp>.json` and its summary to the daemon's store, where `/agatho` shows it as **verified**. See [eval/README.md](eval/README.md).

## Permissions

What the agent may do on your machine is decided by golem's permission engine, with the same files
whether the daemon runs locally (`effector = "local"`, the default) or the tools run on your
machine through golem (`effector = "client"`): `~/.config/golem/permissions.toml`, `secrets.toml`,
the audit log and the undo journal. In the default `auto` mode a plain command runs confined to the
workspace (no network, home hidden, `.git/` read-only) without a question; destructive commands,
writes outside the folder, network, no sandbox and secrets ask, and `/permissions` in golem changes
all of it. The agent follows you to other folders: the mind opens one with `folder_open` (without a
question when you typed the path, otherwise it asks; credential paths, `/` and your home directory
itself are never opened this way), and `/folder open|close` and `/permissions` manage them. `policy.toml` stays the daemon's own layer: it tightens things when the context holds
untrusted content. See [golem/README.md](golem/README.md) (Permissions, Secrets).

## Smoke test

```bash
bash tools/smoke/run.sh          # builds both workspaces, runs daemon + golem against a mock provider
SYNTHETIC_API_KEY=... bash tools/smoke/run.sh --real   # real Synthetic, syn:small:text
```

The default mode starts `tools/smoke/mock_anthropic.py` and an `agd daemon` in a temp dir and checks
`agd status`, `agd send`, `golem --once`, a pty-driven interactive golem session
(`tools/smoke/drive_golem.py`) and `agd tui --once`, printing PASS/FAIL per check (non-zero exit on
any failure; the temp dir, daemon and mock are always cleaned up). `--real` skips the mock and only
checks that a turn completes with a non-empty reply, printing the reported token usage.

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
