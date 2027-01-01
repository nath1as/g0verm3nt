# xenosynthesis

<p align="center">
  <img src="web/static/xenosynthesis.png" width="280" height="280" alt="xenosynthesis — a cloud of particles forming a wireframe globe" />
  <br />
  <a href="web/static/xenosynthesis.gif?raw=true">View animation (GIF, 25 MB)</a>
</p>

xenosynthesis is the project behind the hosted API and the local Golem terminal interface. The agathodaemon harness runs in Rust and uses [aeXistence](../aeXistence) for storage.

[Xenosynthesis Watch](golem/crates/xeno-watch/README.md) checks recurring decisions from a scheduler such as Hermes. It explains changes and can skip the network while a local fact still settles the question. See [agent products](docs/business/AGENT-PRODUCTS.md) for pilot scope and evaluation.

Instead of disposable, project-bound chat sessions, **`agathodaemon`** runs a single always-on local daemon (`agathodaemond`) backed by `aexistence`'s **Present / History / Future** ontology:

- **Present** = fluid working context composed dynamically from mounted project, topic, external, and subagent/swarm shards (disk + `.git` remain the source of truth for live repo files).
- **History** = immutable, lossless, content-addressed record of everything that ever happened.
- **Future** = open reusable deterministic derivations tracked via `standing` (`given` / `current` / `stale`).
- **Cache-Aware Materializer (`Resolve`)** = projects the fluid `Present` into frozen `tools[]` + Tier 0 frozen core → Tier 1 time-pinned mounted shards → Tier 2 epoch-immutable append-only tail with rolling BP 3 and 3-trigger rebasing, minimizing both raw tokens and billed KV-cache cost (**7.06× cheaper** than linear transcript / naive fluid context on `agd bench`).
- **Providers (`agd-providers`)** = 4 clean streaming wire dialects covering Anthropic, OpenAI (`/v1/responses`), Gemini, Synthetic (`Kimi`, `DeepSeek`, `GLM`, `syn:*`), and Local (`llama.cpp`, `vLLM`, `SGLang`, `Ollama`, `Exo`) with slot-0 pinning (`MultiSlot`) and fail-fast single-slot guards.
- **Generic Extension Surface** = configurable lifecycle hooks (`Wake`, `PreTurn`, pure `Stop` vetoes, `PostYield`, `Sleep` + crash-safe epoch-rotated JSONL mirror), lock-free `agd infer --no-hooks` (`AGD_NO_HOOKS=1`), and durable scheduled `Intention`s with zero-token-cost Rest.
- **Protected Kernel & Computer Access** = declarative `policy.toml` capability rules, scoped `TaintLevel` attenuation + `/clean`, 3-tier precision secret redactor, fail-closed Linux `bwrap`/Landlock sandboxing, durable pre-dispatch receipts, `hashline`/`apply_patch`, speculative `preview_edit` in isolated `Future` worktrees, cross-epoch MinHash `shard_recall`, idle `Sleep` memory consolidation, `rg`+`git` dirty-aware worktrees + 3-way merge gate, JSON-RPC 2.0 stdio + Streamable HTTP MCP client (discovery digest pinning), and `computer-use-linux` AT-SPI desktop control with active-window allowlists.
- **Interface (`agd` / `agathodaemond`)** = `0600` Unix-socket daemon (`SO_PEERCRED` UID verified) + flicker-free differential ANSI 3-lane TUI (`Now` / `Next` / `Ambient` attention lanes, KV-cache sparkline, inspector drawer, slash command palette, `steer` / `followUp` queues) + CLI (`agd`) + containerized SWE-bench driver (`tools/swebench_smoke.py --mode agd`).
- **[Aessence decisions](crates/agd-gateway/DECISIONS.md)** let the gateway answer Boolean policies locally, reuse scoped aeXistence observations and ask a provider only about approved records that can change the result.
- **[Chat extraction](crates/agd-gateway/DECISIONS.md#extracting-questions-from-chat)** recognizes independent record questions in ordinary chat requests and reuses individual classifications across changes to the list or threshold.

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

## Using a local Codex sign-in with Golem

On the machine running the personal daemon, `codex login status` should report a ChatGPT login.
Set the model and the installed CLI path in `~/.config/agathodaemon/config.toml`:

```toml
default_model = "codex:gpt-6.2-astra"

[providers.codex]
executable = "/absolute/path/to/codex"  # output of command -v codex
```

Restart the daemon, open `golem`, and enter `/model codex:gpt-6.2-astra` if you have a
previously saved model selection. Use a model available to your Codex account. Each inference
runs an ephemeral, read-only `codex exec` through the local CLI's sign-in. Golem supplies its
conversation and tool definitions, executes requested tools through its permission engine, and
displays the reply when the CLI finishes. Token usage counts toward the signed-in account.
This adapter supports text and Golem tool calls on a local daemon.

When switching an existing installation, also check `[decider]`. Explore and verifier workers
use `fast_model`, and coder and plan workers use `deep_model`. For a Codex-only setup, set
both to the same `codex:<model>` as the default. Omit `router_model` to route by rules
without a classifier call. An explicit `local:default` still requires a running local model
server.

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

## Store home

By default the mind's store is a directory (`~/.local/share/agathodaemon/store/`) and nothing below applies. For a mind hosted on a container whose disk does not survive a sleep, the store's truth can be a bucket (AWS S3, Cloudflare R2, MinIO) with the local disk as a cache:

```toml
[store]
home = "s3"                       # "dir" (default) or "s3"
endpoint = "https://<account>.r2.cloudflarestorage.com"
bucket = "minds"
prefix = "tenant-42/"             # empty, or ending in "/"
region = "auto"                   # "auto" for R2
access_key_env = "AGD_S3_ACCESS_KEY_ID"        # names of environment variables; the
secret_key_env = "AGD_S3_SECRET_ACCESS_KEY"    # credentials are never in this file
session_token_env = "AGD_S3_SESSION_TOKEN"     # optional
cache_dir = "/var/cache/agd"      # required; may vanish at any moment
cache_budget_bytes = 536870912    # optional bound on the cache
durability = { batch = { changes = 16, millis = 1000 } }  # or "every_change" or "flush"
```

- The credentials are read from the named variables at start, registered with the secret redactor and never logged.
- `AGD_VAULT_KEY` is required: the provider-key vault, the chosen model, prices, MCP pins and the eval summary are kept in the store (the vault only encrypted) and laid down again on the new disk at start.
- Opening the store takes it: an instance that was running on it is fenced, tells its clients "this mind was opened elsewhere; this instance is stopping", writes nothing more and exits with status 75.
- The daemon says a turn finished, that it is idle, a key or a model choice was accepted, or that it is shutting down only after the change is in the bucket; a failed save is shown and retried, and the daemon does not report idle meanwhile. With the default durability an abrupt kill loses at most 16 changes and, with the daemon running, nothing older than about a second.
- Hidden helpers: `agd store usage [--json]`, `agd store export <file>`, `agd store import-state --from <dir>` (carry a local store's state files into the bucket). On a homed store they take it, so run them with the daemon stopped.
- **Status:** the S3 driver is tested in the library against an in-process S3 server only. The daemon is tested over an in-memory home. Nothing here has run against a real bucket until the opt-in test is run: `cargo test -p agd-runtime --test homed -- --ignored real_bucket` with `CNT_S3_ENDPOINT`, `CNT_S3_BUCKET`, `CNT_S3_ACCESS_KEY`, `CNT_S3_SECRET_KEY` set (a unique prefix is used and left in the bucket).

See [docs/HOSTING-RUNBOOK.md](docs/HOSTING-RUNBOOK.md) (draft, not run).

## Documents

- [ARCHITECTURE.md](ARCHITECTURE.md) — Complete 5-crate Rust architecture (v3), Continuum data model, Cache-Aware Materializer, Wire State Machine, generic hook surface, kernel policy, and M0–M5 delivery roadmap.
- [docs/aexistence-requirements.md](docs/aexistence-requirements.md) — Universal library requirements brief (v3) for `/home/nathias/Code/aeXistence`.
- [docs/continuous-self.md](docs/continuous-self.md) — Reference design note on persistent rest, intentions, and core guards.
