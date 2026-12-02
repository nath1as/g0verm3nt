# Golem and the hosted service: plan and chunk specs

*2026-12-01. Supersedes nothing in `ARCHITECTURE.md` yet; that document is updated chunk by chunk as the work lands.*

## 0. Status (2026-12-01, end of day)

| Done | Commit(s) |
|---|---|
| H1 retire `agy`, H2 doc fixes | `e0a7d40` |
| C1 `agd-proto`, C2 `agd-client`, C3 `golem`, moved into `golem/` workspace | `1edb02d`, `8d89420`, `e2634af`, `2c3534a` |
| C4 protocol v1 (handshake, envelope, subscribe and push, richer events) | `e9717b3`, `682c49e` |
| C5 command registry | `b64d9c3` |
| Website `web/` (SvelteKit on Cloudflare, Supabase auth), not deployed | `9f5f9be` |
| Hosted client: WebSocket transport, device login, `golem login`/`--hosted` | `26f4eaa`, `1f23577` |
| Synthetic model names, flash default, startup warnings, `tools/smoke/run.sh` | `76a85bc` |
| E1a `agd-effector`, E1b `Effector` trait and routing, E2 remote effector and guard, E2b home hiding, E3 hosted profile | `7490071`, `b7b06b6`, `d5fcf98`, `9349d99`, and this commit's parent |

**Changed since this plan was written:** hosting waits for distributed aeXistence and will be scale-to-zero, not a rented server; sign-in and the account database use Supabase; see `docs/INFRASTRUCTURE.md` section 0 and `docs/specs/`.

**Not yet verified by a person:** golem in a real terminal; a real turn against Synthetic (`tools/smoke/run.sh --real` needs `SYNTHETIC_API_KEY`); anything against a deployed website.

**Added 2026-12-02 (see `docs/specs/`):** permissions and secrets (built), opened folders (built), measurement and `/agatho` (built), golem Vim interface (built); designs awaiting build: threads, skills and agent types, browser, apperception (Jarvis) and our own apperception model (`APPERCEPTION-MODEL.md`), early-user feature requests.

**Next, in order (original list, partly superseded by the line above):** brief for aeXistence (phase 7, now including the object-storage backend); P1 and P4 (provider keys entered in golem with `/login`, vault); slash commands C6–C13; the token-verifying WebSocket endpoint in front of a daemon; H3 (port the A/B eval); E4–E6; first deployment of `web/` (owner's step).

## 1. Decisions (settled with the owner)

| # | Decision |
|---|---|
| D1 | **Mind/hands split.** The mind (Continuum, aeXistence, materializer, elision, decider, provider calls) runs only on our servers. The hands (running commands, reading and writing files) run on the user's machine inside golem. |
| D2 | **Users never get the daemon.** Only `golem` is distributed. Golem may leak; it must contain no core logic. |
| D3 | **Auth at launch is API keys** for Anthropic, OpenAI, Gemini and any OpenAI-compatible endpoint. "Sign in with ChatGPT" is added through OpenAI's official programme (local personal use first, hosted after approval). No unofficial subscription logins. |
| D4 | **The `agy` wrapper is retired.** |
| D5 | **Provider calls are made by the server** with the user's key from a per-tenant vault. A client-relay mode is reserved in the protocol and not built. |
| D6 | **One daemon process per tenant, hibernated when idle.** A multi-tenant process is considered only after measuring footprint (chunk T2). |
| D7 | **aeXistence sharing in order:** public read-only pool early; shared results on public inputs later, opt-in; private blob dedup only if a measured duplicate ratio justifies it. |
| D8 | **Our cost is compute, RAM, disk and bandwidth.** Token cost is the user's; using their tokens well is the product. |

## 2. Target architecture

```text
user machine                          our servers
┌──────────────────────────┐          ┌─────────┐   ┌──────────────────────────────┐
│ golem                    │  WSS     │ gateway │   │ agathodaemond (one per tenant)│
│  TUI + command registry  │◄────────►│ auth,   │◄─►│  Continuum on aeXistence      │──► user's LLM
│  executor + approvals    │ agd-proto│ routing,│uds│  RemoteEffector ──► golem     │    provider
│  deps: proto, client     │          │ spawner │   │  vault (keys in memory only)  │
└──────────────────────────┘          └─────────┘   └──────────────────────────────┘
```

Local owner mode is the same binary pair over the Unix socket, with `LocalEffector` available so scheduled intentions can act with no golem attached.

### Crates

| Crate | Contents | May depend on |
|---|---|---|
| `agd-proto` (new) | Wire types and frame codec | serde, serde_json, thiserror |
| `agd-client` (new) | `Transport` trait, Unix-socket client, later WebSocket | agd-proto, tokio |
| `golem` (new, bin) | TUI, command registry, executor, local approvals | agd-proto, agd-client |
| `agd-gateway` (new, bin, phase 6) | TLS/WebSocket, account auth, tenant spawner | agd-proto, agd-client |
| `agd-core`, `agd-runtime`, `agd-aex`, `agd-providers`, `agd-cli` | As today; `agd-core` and `agd-runtime` re-export moved types | — |

## 3. How the work is run

- **One chunk, one commit.** `cargo build --offline` and `cargo test --offline --workspace` pass before each commit.
- **Models.** *Fable* writes specs and reviews diffs for chunks marked "Fable review". *Sonnet* implements. *Haiku* does mechanical edits.
- **Specs are written just in time.** Phases 0–1 are specified below in full. Later phases have scope and acceptance here; their detailed spec is written when the phase before has landed, because it depends on the refactored code.
- **Refactor chunks change no behaviour.** Their acceptance is "existing tests pass unchanged".

## 4. Phase 0: housekeeping

### H1. Retire `agy` — Sonnet
- **Files:** delete `crates/agd-providers/src/agy.rs`; remove references in `agd-providers/src/lib.rs`, `agd-runtime/src/config.rs`, `agd-runtime/src/daemon.rs`, `agd-cli/src/lib.rs`, `tools/live_ab_eval.py`, `README.md`, `ARCHITECTURE.md`, `models.md`.
- **Keep** anything provider-neutral that arrived with agy work (residual reads, hunk echo, tool atlas, decider tiers). Only the provider and its config/alias entries go.
- **Acceptance:** `grep -ri agy crates tools` returns nothing; default model alias resolves to an API-key provider; all tests pass; `tools/` pytest passes.

### H2. Doc truth fixes — Haiku
- `ARCHITECTURE.md` lines 34, 224, 238 say `ratatui`; the TUI is a hand-rolled ANSI diff renderer. Correct the wording. No code.

### H3. Port the live A/B eval to API providers — Sonnet (before harness iteration, not blocking infra)
- H1 deleted `tools/live_ab_eval.py` and its test because the script called models only through `agy`. The A/B harness logic in it is provider-neutral and is needed again when work on the mind resumes.
- Recover both files from commit `e155cac` and replace the `agy` caller with the daemon's own `agd infer` or a direct Anthropic/Synthetic API call.
- **Acceptance:** the recovered test suite passes; one A/B run completes against an API-key provider.

## 5. Phase 1: split logic from UI (pure refactors)

### C1. Extract `agd-proto` — Sonnet, Fable review
**Step 1 (before moving anything): golden fixtures.** Add a test in `agd-runtime` that serialises one value of every `IpcRequest`, `IpcResponse` and `TurnEventKind` variant to JSON and compares it with checked-in files under `crates/agd-runtime/tests/golden/`. Commit. This test must pass unchanged after the move.

**Step 2: move these definitions, with their serde attributes, into `agd-proto`:**

| From | Types |
|---|---|
| `agd-runtime/src/ipc.rs` | `DEFAULT_MAX_IPC_FRAME_BYTES`, `InferRequest`, `InferResponse`, `SubmitQueueMode`, `CleanReport`, `IpcShardSummary`, `DaemonStatusSnapshot`, `StreamSnapshotData`, `IpcRequest`, `IpcResponse`, `TurnEventKind`, `SequencedTurnEvent`, and the length-prefixed frame read/write functions |
| `agd-runtime/src/scheduler.rs` | `Intention`, `IntentionSchedule` (with `next_fire_ms`), `PendingApproval` |
| `agd-core/src/schema.rs` | `ShardId`, `TaintLevel`, `AttentionLane`, `TurnOutcome` |
| `agd-core/src/policy.rs` | `ActionCategory` |
| `agd-core/src/pricing.rs` | `UsageReport` |

**Rules.**
- `agd-proto` is a leaf: it depends on nothing in this workspace. `agd-core` gains a dependency on it.
- Origin modules `pub use agd_proto::…` every moved name, so no call site changes.
- A moved type keeps only methods that need nothing outside `agd-proto`. Any other method becomes an extension trait or free function in its origin crate.
- Codec errors get a small `ProtoError` in `agd-proto`. `IpcError` stays in `agd-runtime` and wraps it.
- Server-side machinery stays put: `DaemonLock`, `SteeringQueue`, `TurnEventRingBuffer`, `ContinuumIpcState`, `UnixIpcServer`, handler traits.

**Acceptance:** golden test and all existing tests pass unchanged; `cargo tree -p agd-proto` lists no workspace crate.

### C2. `agd-client` — Sonnet
- Move `UnixIpcClient` (`ipc.rs` from line 970) into `agd-client` behind `trait Transport { async fn request(&mut self, IpcRequest) -> Result<IpcResponse> }`.
- Include an in-memory `MockTransport` under a `test-util` feature.
- `agd-runtime` and `agd-cli` use `agd-client`; `agd-runtime` re-exports the client for its existing tests.
- **Acceptance:** ipc tests pass through `agd-client`; `cargo tree -p agd-client` shows only `agd-proto` from this workspace.

### C3. `golem` crate — Sonnet
- Move `agd-cli/src/tui.rs`, `agd-runtime/src/tty.rs` and the TUI loop (`agd-cli/src/lib.rs` about lines 765–1012) into `golem/crates/golem`.
- `agd tui` execs `golem` with the same arguments.
- The duplicated model alias table moves with the TUI for now; C6 removes it.
- Add `golem/tools/check_golem_deps.sh`: fails if `cargo tree -p golem` contains `agd-core`, `agd-runtime`, `agd-aex`, `agd-providers` or `cnt`. Run it from the test suite.
- **Acceptance:** TUI tests pass in their new home; dependency gate passes; `golem --once` renders against `MockTransport`.

## 6. Phase 2: protocol v1 — Fable spec, Sonnet implements, Fable review

### C4a. Handshake and envelope
- `Hello{protocol_version, client, auth_token?}` → `Welcome{server_version, capabilities[], continuum_id}`.
- Every frame becomes `Envelope{id, body}` where `body` is one of `Request`, `Response`, `Event`, `ServerRequest`, `ClientResponse`. The last two carry effector calls (phase 3) and are reserved for a provider relay.
- **Acceptance:** a version mismatch yields a typed error; an old client gets a clear refusal, not a parse failure.

### C4b. Server push
- `Subscribe{since_event_id}` replaces the 60 ms `ClientAttach` + `Status` polling. `record_event` (`daemon.rs` about line 466) feeds a bounded broadcast; a lagging client gets a gap marker and resnapshots.
- **Acceptance:** events arrive in order from `TurnStarted` to `TurnFinished` with no polling; an idle golem sends zero requests in 5 s; a stalled client never blocks the turn loop; reconnect replays or reports a gap.

### C4c. Richer events
- Add `ToolCallStarted{args_preview}`, `ToolCallFinished{summary}`, `Usage`, `StatusChanged`, `ApprovalRequested`, `ApprovalResolved`, `ModelChanged`, `RebasePerformed{trigger}`.

### C5. Command registry — Sonnet
- `golem/src/commands.rs`: a static table of `CommandSpec{name, aliases, summary, usage, args, requires, run}`. Help, the hint line and tab completion are generated from it. Commands whose capability is absent from `Welcome` are hidden.
- **Acceptance:** one table-driven test per command; `/nope` produces a local error and no turn.

## 7. Phase 3: effector — Fable spec, Sonnet implements, Fable review

The design rule: **golem is a dumb, stable executor.** Tool semantics stay on the server, so adding or changing a tool never needs a golem release and nothing about elision or edit resolution reaches the client.

### E1. `Effector` trait and `LocalEffector` (pure refactor)
- Primitive operations: `fs_read{path, ranges}`, `fs_stat`, `fs_list`, `fs_write{path, bytes, expect_hash}` (atomic), `exec{argv, cwd, env, timeout, sandbox_profile}` with streamed output, `cancel{op_id}`.
- Route every host touchpoint through it: `tools.rs`, `sandbox.rs`, `worktree.rs` (`rg`, `git`, `cp`), `orchestration_tools.rs` (`git`), `hooks.rs`, stdio servers in `mcp.rs`, `desktop.rs`. Daemon state files (`daemon.rs`, `store_file.rs`, `config.rs`) are not effects and stay direct.
- **Acceptance:** existing tests pass unchanged.

### E2. Golem executor and local approvals
- Golem answers `ServerRequest` effector calls. It holds the user's allowlist and shows approval prompts; the server cannot bypass them. Paths are confined to the workspace root the user opened.
- **Acceptance:** an `exec` outside the allowlist is not run until approved in golem; a path escaping the root is refused.

### E3. `RemoteEffector` and hosted profile
- In the hosted profile the daemon cannot construct `LocalEffector`.
- **Acceptance:** an end-to-end turn over `MockTransport` leaves all file changes in the client's temp directory and none on the daemon side; a client disconnect mid-tool resolves receipts as `Indeterminate` and the next turn is wire-valid.

### E4. Round-trip efficiency
- Batch a turn's parallel tool calls into one frame; compress frames; skip re-upload of file content the server already holds, by hash.

## 8. Phase 4: commands (after phase 2; independent of each other)

| # | Command | Daemon work | Model |
|---|---|---|---|
| C6 | `/model` | `SetModel`, `ListModels`; switch deferred to turn boundary; client alias table deleted | Sonnet |
| C7 | `/effort` | `SetEffort`; applied at a rebase boundary | Sonnet, Fable review of cache impact |
| C8 | interrupt (Esc) | Cancel the turn; pair synthetic tool results; resolve receipts; `TurnOutcome::InterruptedByUser` | Fable spec, Sonnet |
| C9 | `/compact` `/new` `/clear` | `RebaseTrigger::UserRequested`; History never deleted | Fable spec, Sonnet |
| C10 | `/history` `/resume` | Structured, paginated transcript; no pre-rendered lines | Sonnet |
| C11 | `/cost` `/context` | Expose per-model ledger and context breakdown | Sonnet |
| C12 | `/mcp` | List, pin, unpin, reload | Sonnet |
| C13 | `/permissions` | Policy overlay that can only tighten for untrusted egress | Fable spec, Sonnet |
| C14 | `/login` `/logout` `/provider` | See phase 5 | — |

## 9. Phase 5: providers and auth

- **P1. Runtime credentials — Fable spec, Sonnet.** The router is built once at boot today (`config.rs` about line 411). Make it hot-swappable; `/login` validates a key with one cheap call and stores it. Secrets go to the redactor and never into History, events, `Status` or logs. Acceptance: a turn succeeds after `/login` with no restart; a grep test finds the secret nowhere on disk outside the vault.
- **P2. OpenAI-compatible preset — Haiku.** A named preset over the existing `chat_completions` dialect so one key (for example an aggregator's) reaches many models.
- **P3. Sign in with ChatGPT — Fable spike, then Sonnet.** Start by reading OpenAI's developer documentation for the programme; nothing here has been checked against it. Local personal use first. Hosted use waits for OpenAI's approval.
- **P4. Vault — Fable spec, Sonnet.** Per-tenant encrypted keys, decrypted only into daemon memory.

## 10. Phase 6: hosted

| # | Chunk | Model |
|---|---|---|
| T1 | Move process-global daemon state (`continuum_id`, ledger, `active_model`, workspace root) into a `Continuum` struct | Sonnet, Fable review |
| T2 | Measure per-tenant resident memory, open file descriptors, wake time and disk growth; record in `docs/` | Sonnet |
| T3 | WebSocket transport in `agd-client`; `agd-gateway` with account auth, tenant spawner, idle hibernation | Fable spec, Sonnet |
| T4 | Egress policy for server-side web and remote MCP calls (block internal address ranges) | Fable |
| T5 | Deployment, backup, tenant export and deletion | Fable spec, Sonnet |

T2 decides whether D6 stands or a multi-tenant process is worth building.

## 11. Phase 7: brief for aeXistence — Sonnet drafts, Fable review

To be written as an addendum to `docs/aexistence-requirements.md`:

1. Cheap hibernate and wake of a History (bounded memory and descriptors; measured open time).
2. Per-History logical and physical usage accounting without opening the trace.
3. Read-only links from a tenant's History into a shared public History, with a guarantee that tenants cannot write to it.
4. An offline duplicate-ratio estimator across Histories, to decide D7's third tier on evidence.
5. Cold-tier eviction of a History to object storage and rehydration (building on `cnt-sync`).
6. Later: a shared derivation cache keyed on public inputs, with per-entry provenance and opt-in.

## 12. Owner actions (not code)

- Apply to OpenAI's sign-in programme for a hosted app.
- Get a legal read of provider terms and of holding customers' API keys.
- Privacy, export and deletion policy for hosted History (users' file contents and tool output are stored on our servers).

## 13. Order

*Owner's test providers (2026-12-01): Synthetic (API key, works today) and a ChatGPT subscription. The second needs P1 and the local part of P3, so those two are pulled forward to directly after C5. The default model moves from `anthropic:` to a Synthetic model once C1 has landed.*

H1, H2 → C1 → C2 → C3 → C4a–c → C5 → P1 → P3 (local) → E1 → E2 → E3 → (C6–C13, P2, P4 in parallel) → E4 → T1 → T2 → T3–T5. The aeXistence brief (phase 7) can be sent as soon as this plan is accepted.
