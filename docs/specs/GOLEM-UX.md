# Golem interface: Claude Code's look, Neovim's hands

*Spec for implementation. The owner's brief: recreate the Claude Code terminal interface as the starting base (transcript, input box, a proper footer), and make it feel like Neovim wherever that makes sense. This replaces the current three-lane layout.*

## 1. The screen

Full screen, alternate screen buffer. Four regions, top to bottom:

```text
 > fix the failing test in parser                                             ← transcript
                                                                                (scrolls; fills the screen)
 ● The test fails because `parse_span` drops the last token. I'll read it.

 ● fs_read(src/parser.rs)
   ⎿ 212 lines
 ● bash(cargo test parser)
   ⎿ exit 0 · 34 passed

 ─ 1.9k in · 70 out · 63% cached · $0.0011 · 3.2s ─

 ✻ Thinking… 12s · ↑ 1.9k ↓ 70                                               ← activity line (only while a turn runs)
╭──────────────────────────────────────────────────────────────────────────╮
│ > _                                                                        │ ← input box (1 to 8 lines, grows)
╰──────────────────────────────────────────────────────────────────────────╯
 INSERT  syn:small:text  ~/Code/proj                 63% cached  $0.0011  ● local   ← status line
 ? shortcuts · / commands · esc normal mode                                   ← message line
```

- **Transcript**: everything said and done, newest at the bottom.
- **Activity line**: a spinner, what is happening (`Thinking…`, `Running bash…`, `Waiting for approval…`), elapsed seconds, tokens in and out so far. Hidden when idle. Shows `esc to interrupt` only if the daemon advertises an `interrupt` capability.
- **Input box**: rounded border, `> ` prompt, wraps and grows to 8 lines, then scrolls.
- **Status line** (Neovim's): a coloured mode block, then model, workspace directory; on the right cache hit rate, cost, connection. A taint badge appears only when the mind is not `trusted`; a pending-approval count appears only when above zero.
- **Message line** (Neovim's command line): key hints for the current mode; one-line results and errors (errors in red, cleared on the next key or after 5 s); the `:` command input; the `/` search input.

Queued follow-ups appear as dim lines directly above the input box (`⧗ queued: text`).

With an empty transcript, show a welcome block: `golem`, the line `minds for hire`, version, where it is connected (local socket or hosted), model, workspace, and three short tips.

## 2. Transcript items

| Item | Looks like |
|---|---|
| User message | `> text`, bold. A message from another source shows its tag dim: `> [cron] text`. A steer shows `↳ steer`. |
| Assistant text | `● ` then the text rendered as Markdown: headings bold, bold, italic, inline code in the accent colour, fenced code blocks indented with a dim left rule and the language name, lists, block quotes, links underlined. Wrapped to the width. |
| Reasoning | While streaming: `✻ Thinking…` with the last three lines dim and italic. When finished: one line `✻ Thought for 4s`, folded. |
| Tool call | `● name(args preview)`; the bullet is a spinner in yellow while running, green when done, red on error. Under it `  ⎿ summary` dim. |
| Notice | One dim line with a glyph: `↻ context rebased (ttl expired)`, `⇄ model changed to …`, `⚠ stop blocked: …`, connection lost and restored. |
| Local output | Multi-line output of a local command (`/help`, `/provider`, `/status`): a block with a dim left bar. It is not part of the conversation. One-line results go to the message line instead. |
| Turn end | A dim rule with usage: `─ 1.9k in · 70 out · 63% cached · $0.0011 · 3.2s ─`. |

While the view is at the bottom it follows new output. If the user has scrolled up, it stays put and the input box's top border shows `↓ 12 new lines`.

## 3. Modes and keys

The mode is always visible in the status line, and the cursor shape follows it (bar in INSERT, block in NORMAL).

### INSERT: typing goes to the input box

*Golem starts in NORMAL mode (decided 2026-12-01), with the cursor at the end of the transcript; `i` begins typing.*

| Key | Action |
|---|---|
| Enter | Send (steers a running turn, otherwise starts one) |
| Alt-Enter | Queue as a follow-up |
| Ctrl-J, Shift-Enter where the terminal reports it | New line |
| Up / Down | Previous / next prompt from this session's history when the input is one line; otherwise move the cursor |
| Ctrl-A / Ctrl-E, Home / End, Alt-B / Alt-F, Ctrl-W, Ctrl-U, Ctrl-K, arrows | Line editing |
| Paste | Inserted as text, including newlines; never submitted by the paste |
| `/` as the first character | Command menu (section 4) |
| `?` on an empty input | Help overlay |
| Esc | Close the menu if open; otherwise go to NORMAL |
| Ctrl-C | Clear the input if it has text; otherwise show `press ctrl-c again to quit` and quit on a second press within 1 s |
| Ctrl-D on an empty input | Quit |

### NORMAL: the keyboard drives the transcript
| Key | Action |
|---|---|
| `j` / `k`, arrows | Scroll a line |
| Ctrl-D / Ctrl-U | Half a page |
| Ctrl-F / Ctrl-B, PageDown / PageUp | A page |
| `gg` / `G` | Top / bottom (`G` resumes following) |
| `{` / `}` | Select the previous / next message; the selected item has a bar in the gutter |
| `za` or Tab | Fold or unfold the selected item (reasoning, tool call, long local output) |
| `zR` / `zM` | Unfold all / fold all |
| `yy` | Copy the selected item's text to the clipboard (OSC 52) and say so on the message line |
| `/` | Search the transcript (incremental; matches highlighted); `n` / `N` next / previous; Esc clears |
| `:` | COMMAND mode |
| `i`, `a`, `A`, `I` | INSERT (cursor at the end, or at the start for `I`) |
| `?` | Help overlay |
| `ZZ` | Quit |
| Esc | Clear search highlight and any pending key prefix |

### COMMAND (`:`): the message line becomes an input
The same commands as the slash commands, without the slash: `:model flash`, `:provider`, `:status`, `:help`. Extra names in the Neovim habit: `:q`, `:quit`, `:wq` (all quit), `:h` (help). Tab completes with the same menu. Enter runs; Esc cancels.

### Approvals
A pending approval, from the daemon or from golem's own guard, shows as a box at the bottom of the transcript:

```text
╭ Approval needed ───────────────────────────────────────────╮
│ run command                                                  │
│   cargo publish                                              │
│ why: the command runs without a sandbox                      │
│                                                              │
│  y  yes     A  yes, always for this command     n  no        │
╰──────────────────────────────────────────────────────────────╯
```

- It is answered **from NORMAL mode only**: `y`, `n`, and `A` (capital, offered only where "always" exists). In INSERT mode the message line says `approval needed · esc then y / n`. Typing a message can therefore never answer an approval by accident.
- For 400 ms after the box appears, its keys are ignored.
- With several pending, the box shows `1 of 3` and `]` / `[` move between them.
- `/approve <id>`, `/approve <id> always` and `/deny <id>` keep working.
- Server-supplied text in the box is sanitised as today, and a truncated command says so and offers `o` to open it in full in an overlay.

### Secret entry
`/provider add <name>` turns the input box into `API key for <name>` with bullets, and the mode block reads `SECRET`. All the existing guarantees stay: nothing typed there is rendered, stored or logged.

### Overlays
Help (`?`), inspector, a long approval in full. `q` or Esc closes one.

## 4. Command menu

Typing `/` at the start of the input (or anything in COMMAND mode) opens a menu above the input: matching commands with their one-line summaries, the best match selected. Tab or Down / Ctrl-N moves down, Shift-Tab or Up / Ctrl-P moves up, Enter accepts and, if the command takes no argument, runs it. Arguments complete the same way where a completer exists. Everything comes from the existing command registry; commands the daemon lacks a capability for are not listed.

### 4.1 Pickers: a command without its argument lists every choice

A command that needs an argument and is run without one opens a **picker**: the same menu, taller (up to half the screen), listing every valid value with a short description, filtered as the user types. Enter runs the command with the selected value; Esc cancels. The same list appears as completion after typing the command and a space.

| Command | The picker lists | Source |
|---|---|---|
| `/model` | Every model the daemon can route to, grouped by provider; the active one marked; models whose provider has no key shown dim with `no key` and not selectable | `ListModels` (4.2) |
| `/provider add`, `/provider remove`, `/login`, `/logout` | Providers with their state (`key from vault`, `key from env`, `no key`) | `ProviderList` |
| `/unmount`, `/refresh` | Mounted shards | status already held |
| `/approve`, `/deny` | Pending approvals with operation and target | status already held |
| `/intention-cancel` | Scheduled intentions with their next run | `IntentionList` |
| `/inspect` | Inspectable items | state already held |

A command whose argument is free text and has no list (`/mount <shard>` until the daemon can list mountable shards) shows its usage on the message line instead. New commands added later follow the same rule, so the registry's argument description carries a "choices" source, and the picker is generic over it. While a list is being fetched the picker shows `loading…`; a failed fetch shows the error on the message line.

### 4.2 Models on the server (plan chunk C6)

Today `/model` only sets an override inside golem. It moves to the daemon:

- `Request::ListModels` → `Response::ModelList { active: String, models: Vec<ModelInfo> }` with `ModelInfo { spec, provider, aliases: Vec<String>, available: bool, is_default: bool, note: Option<String> }`. `spec` is the full form (`synthetic:hf:zai-org/GLM-5.3`).
- The list is the daemon's built-in aliases plus, where it can be fetched, the provider's own live catalogue (the provider's model-listing endpoint, cached for ten minutes, with a short timeout). If the catalogue cannot be fetched the built-in list is returned and `note` on the provider's first entry says so. Fetching uses the stored key and never exposes it.
- `Request::SetModel { model }` → `Ack` or `Error{code:"unknown_model" | "provider_not_configured"}`. It takes effect at the next turn boundary (a turn in flight keeps its model, because provider-signed reasoning is pinned to it) and then emits `ModelChanged`. The choice persists across daemon restarts.
- Capability `models`. Golem's local override is removed; `/model <name>` sends `SetModel`, and the status line shows the model from `StatusChanged` / `ModelChanged`.

### 4.3 Commands the user does and does not get (decided 2026-12-01)

Mounting and unmounting shards is the mind's own context management: the model has tools for it. Users do not get it.

- **Removed from golem:** `/mount`, `/unmount`, `/refresh`, `/shards`, and the shard list in the status line. Their pickers go with them.
- **Kept for the owner:** the `agd shard …` admin CLI against a local daemon.
- **Hosted:** in client-effector mode the daemon refuses `ShardMount`, `ShardUnmount`, `ShardRefresh` and `ShardList` from a client (`not available for a hosted mind`) and does not advertise the `shards` capability.
- **Renamed:** `/clean` becomes `/forget-untrusted` ("drop untrusted outside content from the mind's context"). `/clean` remains as an unlisted alias. The `agd clean` CLI keeps its name.
- **New, read-only:** `/context` shows what the mind is holding and how full it is, without internals:

```text
 context · 41% of 128k tokens
   ████████████░░░░░░░░░░░░░░░░░░
   instructions             6.2k
   tools                    4.1k
   memory                  11.8k
   conversation            18.3k
   files and tool results  12.4k
 last rebuilt 14 min ago (cache expired) · cache hit 71% on the last call
 untrusted content: none
```

  Protocol: `Request::ContextReport` → `Response::ContextReport { budget_tokens, used_tokens, parts: Vec<{label, tokens}>, last_rebase: Option<{age_ms, reason}>, last_cache_hit_pct, untrusted_sources: u32 }`, capability `context`. The labels are the five above; the daemon maps its tiers onto them and never sends shard names, keys or tier names. Token figures are estimates and say so (`~`) when not provider-reported. Shown as a local block in the transcript.
- **New:** `/agatho` (see `AGATHO-METRICS.md`).

## 5. Structured transcript (protocol and daemon)

The daemon sends the transcript today as pre-rendered lines. The interface above needs items.

- New `TranscriptItem` in `agd-proto`, tagged `"type"`:
  - `User { text, source, queue_mode, ts_ms }`
  - `Assistant { text }`
  - `Reasoning { text, duration_ms }`
  - `Tool { tool_call_id, name, args_preview, status: "running" | "ok" | "error", summary }`
  - `Notice { kind: "stop_blocked" | "steer" | "rebase" | "model_changed" | "attention" | "info" | "error", text }`
  - `TurnEnd { outcome, usage, model, duration_ms }`
- `StreamSnapshotData` gains `transcript: Vec<TranscriptItem>` (the most recent 2,000 items), `partial_text` and `partial_reasoning` for a turn in progress. `committed_lines` stays for older clients. All additions are optional on the wire so existing golden files do not change.
- New event `UserMessage { text, source, queue_mode }`, emitted when the daemon takes a prompt into a turn, so a client sees prompts that came from elsewhere (`agd send`, a schedule).
- Capability string `transcript.v1`.
- The daemon builds the items from the same events it builds the lines from. After a daemon restart, rebuild what the source of the lines allows, and say in the report what could not be recovered as structure.
- Text in items passes through the secret redactor exactly as the lines do.

## 6. Implementation notes for golem

- Use **ratatui with crossterm** for layout, styled text, key and paste events, and resize. Keep the hand-written renderer out of the new path. Mouse capture stays off so the terminal's own text selection keeps working.
- Structure: an `App` state with a pure update function (`key or daemon event in, list of actions out`), a transcript model (items, folds, selection, search, a wrap cache keyed by width), widgets for each region, a keymap table that the help overlay is generated from, a theme struct. Markdown through a parser crate into styled lines.
- Colours: the terminal's own 16 colours plus one accent; honour `NO_COLOR`.
- A panic or an error must restore the terminal.
- Everything that exists keeps working: the command registry, capabilities, masked secret entry and its no-leak tests, guard prompts, reconnect with backoff, hosted mode, `--once` (which prints one rendered frame as plain text).

## 7. Tests and acceptance

- State machine: every key in the tables above, per mode, as table-driven tests on the pure update function. Mode transitions; the approval rule (no key typed in INSERT can answer one; the 400 ms guard); Ctrl-C behaviour.
- Rendering on ratatui's test backend at 80×24 and 120×40: each transcript item kind; the welcome block; streaming with follow and with the view scrolled up (`↓ N new lines`); the command menu; the approval box; secret entry showing only bullets; the status line in each mode; narrow widths down to 40 columns without a panic.
- Markdown: a fixture with headings, lists, a fenced block, inline code and a long line wraps correctly.
- Search finds, highlights and cycles; folds toggle; `yy` emits the OSC 52 sequence.
- The existing secret-entry, guard, registry, reconnect and hosted tests pass (adapted to the new state type where needed, with the same assertions).
- `tools/smoke/run.sh` passes with its pty drivers updated to the new screen.
- Both workspaces build without warnings; `golem/tools/check_golem_deps.sh` passes.

## 8. Not in this chunk

Vim motions inside the input box, visual selection, mouse support, themes, `@file` mentions, paging to transcript older than the snapshot, full tool output on demand, interrupt.
