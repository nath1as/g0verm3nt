# Protocol v1 (chunk C4)

*Spec for implementation. Read `docs/GOLEM-HOSTED-PLAN.md` sections 2, 3 and 6 first. Wire types live in `golem/crates/agd-proto`; the client in `golem/crates/agd-client`; the server in `crates/agd-runtime/src/ipc.rs` and `daemon.rs`.*

## 1. Goals

1. A versioned handshake, so a mismatched client gets a clear refusal.
2. One connection carries requests, responses and server-pushed events, so golem stops polling.
3. The server can send requests to the client. Nothing uses this yet; the effector will.
4. The same frames work over a Unix socket today and a WebSocket later.

Non-goals: authentication (the Unix socket keeps its `SO_PEERCRED` check; hosted auth happens at the WebSocket upgrade, see `AUTH.md`), compression, effector operations.

## 2. Envelope

Every frame is one JSON object:

```json
{ "t": "req", "id": 7, "body": { "kind": "status" } }
```

| `t` | Direction | `id` | `body` |
|---|---|---|---|
| `req` | client → server | chosen by the client, strictly increasing from 1 per connection | `Request` |
| `res` | server → client | the `id` of the request it answers | `Response` |
| `evt` | server → client | the event's `event_id` | `SequencedTurnEvent` |
| `sreq` | server → client | chosen by the server, strictly increasing from 1 per connection | `serde_json::Value` (typed in a later chunk) |
| `cres` | client → server | the `id` of the `sreq` it answers | `serde_json::Value` |

- Rust: `enum Frame { Req{id, body}, Res{id, body}, Evt{id, body}, Sreq{id, body}, Cres{id, body} }` with `#[serde(tag = "t", rename_all = "snake_case")]`.
- `Request` and `Response` are today's `IpcRequest` and `IpcResponse`, renamed with `pub type IpcRequest = Request` aliases kept so existing code compiles. New variants are listed in section 4.
- **Transport framing.** Unix socket: unchanged, a 4-byte length prefix then the JSON, 16 MiB limit. WebSocket (later chunk): one message per frame, no prefix.
- Frames of different kinds interleave freely. A client must accept `evt` and `sreq` frames while waiting for a `res`.
- Requests on one connection are processed **in order, one at a time**; a response is written before the next request is read. Events are written between them as they occur. (A long `infer` therefore delays later requests on its own connection only; `agd infer` uses its own connection.)
- An `sreq` whose body the client does not understand is answered with `cres` body `{"error": {"code": "unsupported", "message": "..."}}`. Until the effector exists the server never sends one, but the client path and a test for it are part of this chunk.

## 3. Handshake

The first frame on a connection must be `req` with body:

```json
{ "kind": "hello", "protocol_version": 1, "client": { "name": "golem", "version": "0.1.0" } }
```

The server answers with body:

```json
{ "kind": "welcome", "protocol_version": 1, "server_version": "0.1.0",
  "capabilities": ["subscribe", "infer", "shards", "intentions", "approvals"],
  "continuum_id": "…", "latest_event_id": 41 }
```

- `PROTOCOL_VERSION: u32 = 1` is a constant in `agd-proto`.
- Version not supported: the server answers `{"kind":"error","code":"unsupported_protocol_version","message":"server speaks 1; client sent N"}` and closes.
- Any first frame that is not `hello`: `error` with code `handshake_required`, then close.
- **Pre-v1 clients** send a bare request object with a top-level `kind` and no `t`. The server detects this on the first frame, replies with a bare pre-v1 `{"kind":"error","code":"unsupported_protocol_version","message":"this daemon requires protocol v1; update golem/agd"}` and closes. No other pre-v1 compatibility is kept.
- `capabilities` is a list of strings. Unknown strings are ignored by the client. `continuum_id` is whatever stable id the daemon has for its Continuum; if none exists yet, use the hex of the Continuum History id.
- `agd-client` performs the handshake inside `connect`. Callers never send `hello` themselves.

## 4. Changes to request, response and event types

All additions are backward-compatible in JSON: new variants, and new optional fields with `#[serde(default, skip_serializing_if = "Option::is_none")]` so existing golden files stay byte-identical.

**Requests added:** `Hello{protocol_version, client: ClientInfo}`, `Subscribe{since_event_id: Option<u64>}`, `Unsubscribe`.

**Responses added:** `Welcome{…}` as above, `Subscribed{events: Vec<SequencedTurnEvent>, latest_event_id: Option<u64>, gap_detected: bool, snapshot: Option<StreamSnapshotData>}`.

**Requests kept but no longer used by golem:** `ClientAttach` (superseded by `Subscribe`; keep it working for one-shot tools).

**Events** (`TurnEventKind`):

| Change | Detail |
|---|---|
| `ToolCallStarted` gains `args_preview: Option<String>` | At most 200 characters, passed through the existing secret redactor before leaving the daemon |
| `ToolCallFinished` gains `summary: Option<String>` | At most 200 characters, redacted |
| New `Usage{model: String, usage: UsageReport}` | After each LLM call |
| New `StatusChanged{status: DaemonStatusSnapshot}` | See section 6 |
| New `ApprovalRequested{approval: PendingApproval}` | |
| New `ApprovalResolved{id: String, approved: bool}` | |
| New `ModelChanged{model: String}` | When `active_model` changes |
| New `RebasePerformed{trigger: String}` | The trigger's existing name as a string |
| New `Gap{latest_event_id: Option<u64>}` | Pushed only to a subscriber that fell behind; never stored in the ring |

## 5. Subscribe and push

### Server
- `ContinuumIpcState` gains a `tokio::sync::broadcast::Sender<SequencedTurnEvent>` (capacity = the ring capacity). `TurnEventRingBuffer::push` stays the single place events are created; right after it stores the event it sends it on the broadcast. A send with no receivers is not an error. **This is the only work the turn loop does for subscribers, and it never blocks.**
- Each connection gets a writer task that owns the socket's write half and a bounded queue (`mpsc`, 1024 frames). Responses and events both go through it.
- On `Subscribe{since_event_id}` the handler, in this order: (1) subscribes to the broadcast; (2) calls `replay_since(since_event_id)`; (3) if `gap_detected`, or `since_event_id` is `None`, builds a `StreamSnapshotData`; (4) queues the `Subscribed` response; (5) starts forwarding broadcast events whose `event_id` is greater than the last replayed id (this de-duplicates the overlap between steps 1 and 2).
- **A slow client must not hurt anyone else.** If the broadcast receiver reports `Lagged`, queue one `Gap` event and continue from the newest. If the connection's queue is full, or a socket write does not complete within 10 seconds, close the connection. The client reconnects and resubscribes.
- `Unsubscribe` stops forwarding. A second `Subscribe` on a subscribed connection replaces the first.
- A connection that never subscribes behaves as before: request, response.

### Client (`agd-client`)
- `Transport` becomes the raw frame layer: `async fn send(&mut self, Frame)`, `async fn recv(&mut self) -> Result<Option<Frame>>`. `UnixTransport` implements it; `MockTransport` is updated to script and record frames.
- New `Client<T: Transport>`: `connect` (handshake, returns `Welcome`), `request(Request) -> Response` (assigns the id, and while waiting buffers any `evt`/`sreq` frames it reads), `next_event() -> Option<ServerMessage>` where `ServerMessage` is `Event(SequencedTurnEvent)` or `Request{id, body}`, and `respond(id, body)`. Keep it a single-task design (no background reader task): `request` and `next_event` both read from the one transport, and frames read by one for the other are queued in the client. This keeps it usable under a `select!` loop.
- The existing typed helper methods (`status()`, `submit_prompt()`, …) move onto `Client` so `agd-cli` call sites change only in how they obtain the client.

### Golem
- On start: `connect`, then `Subscribe{since_event_id: None}` and render from the snapshot.
- The main loop is a `select!` over keyboard input, `client.next_event()` and a render tick. **The 60 ms `ClientAttach` + `Status` polling is removed.**
- On `Gap`, or on reconnect: `Subscribe{since_event_id: last_seen}`; if the response has a snapshot, rebuild the view from it.
- On connection loss: retry with backoff (0.5 s doubling to 5 s), show "reconnecting" in the ambient bar, keep the screen.
- Status in the ambient bar comes from `StatusChanged` events and the snapshot, not from `Status` requests.

## 6. `StatusChanged`

The daemon publishes a `StatusChanged` event carrying a full `DaemonStatusSnapshot` when any of these change: idle flag, active model, effective taint, pending approvals, queued steer or follow-up counts, mounted shards, intentions count, active workers; and once at the end of each turn (for usage totals and cost).

Implement as one function `publish_status()` that builds the snapshot (the code behind the `Status` request already does), compares it with the last published one, and pushes only if different. Call it from the places those values change. Do not call it on every text delta.

## 7. Structured transcript

`StreamSnapshotData.committed_lines` are pre-rendered strings today. That stays in this chunk (it is replaced in chunk C10). Do not add new presentation strings to the protocol.

## 8. Work split and acceptance

Two commits, each with both workspaces building without warnings and all tests passing.

### C4a: envelope and handshake
- `agd-proto`: `Frame`, `PROTOCOL_VERSION`, `ClientInfo`, `Hello`/`Welcome`, codec for frames.
- `agd-client`: `Transport` as raw frames, `Client`, handshake in `connect`, helpers moved, `MockTransport` updated.
- `agd-runtime`: `serve_peer_connection` reads frames, enforces the handshake, detects pre-v1 clients.
- `agd-cli` and golem use `Client`. Golem may still poll in this commit.

Acceptance:
- Existing golden files unchanged; new golden files for each `Frame` kind and for `hello`/`welcome`.
- Tests: wrong version → `unsupported_protocol_version` and close; non-hello first frame → `handshake_required`; a bare pre-v1 request → the bare error and close; unknown `sreq` → `cres` with `unsupported`.
- Every existing ipc and CLI test passes through the new client.

### C4b + C4c: subscribe, push, richer events
Acceptance:
- Events from `TurnStarted` to `TurnFinished` arrive in order on a subscribed connection with no polling request sent (assert on `MockTransport`'s record, or count requests server-side).
- An idle golem loop sends zero frames in 5 seconds (test with a paused clock or a short real wait).
- A subscriber that never reads does not delay `TurnEventRingBuffer::push` (measure push latency with a stalled subscriber) and is disconnected.
- Reconnect with `since_event_id` inside the ring replays exactly the missed events, no duplicates; outside the ring it returns `gap_detected` and a snapshot.
- `args_preview` and `summary` are redacted: a test puts a secret in tool arguments and asserts it does not appear in any event.
- `StatusChanged` is published on an approval request and at turn end, and not on text deltas.
- `golem/tools/check_golem_deps.sh` passes.

## 9. Notes for the implementer

- Do not add dependencies to `agd-proto` beyond what it has. `agd-client` may use `tokio` features `sync` and `time` in addition to its current ones.
- Do not change the meaning of any existing request.
- Where this spec and the code disagree on a detail (a field that does not exist, a function that works differently), stop and report rather than inventing.
