# Measuring agathodaemon: `/agatho`

*Spec for implementation. The owner's question: is the mind actually saving what we claim (the target figure is 87%) without a drop in quality? This spec defines what is recorded, what is estimated, what has to be proven by experiment, and how it is shown.*

## 1. Three kinds of number, never mixed

| Kind | Meaning | Example | Label in the interface |
|---|---|---|---|
| **Measured** | Counted by us or reported by the provider for real calls | Tokens billed, cache hits, tool errors, latency | none |
| **Estimated** | Computed from a stated model of what would have happened otherwise | Cost of the same work in an ordinary append-only harness | `est.` plus the assumptions |
| **Verified** | The result of a controlled experiment with a quality check | Same tasks, same model, two harnesses, solve rate and cost | `verified`, with date, model and sample size |

A savings percentage is shown only with its kind. **"87% without a quality drop" can only be claimed from a verified result.** Measured and estimated numbers tell us where to look and whether the system is healthy; they do not prove it.

Today's 87% comes from `agd bench`, which simulates workloads and a prompt cache (`crates/agd-runtime/src/bench.rs`). That is a model of a model. This spec adds real usage (sections 2 to 4) and a real experiment (section 6).

## 2. What is recorded (measured)

Numbers and names only. **No prompt text, reply text, file content, path or command is ever written to telemetry.**

### Per LLM call
- time, turn id, model, caller role (mind, subagent, decider, headless infer, key validation)
- provider-reported usage: uncached input, cache read, cache write, output, reasoning tokens
- billed cost from the pricing table, and whether the price for that model is known (`pricing_known`)
- latency: time to first token, total
- prompt make-up in estimated tokens: tools, tier 0, tier 1, tier 2
- whether this call followed a rebase, and its trigger
- outcome: ok, retried, provider error class, context overflow

### Per tool call
- tool name, ok or error, duration
- raw output size and lines; size after elision; lines omitted
- for edits: applied, drift detected, hashline mismatch
- for a `verify_cmd`: passed or failed
- **re-read after elision**: the same file or command output requested again within the same turn after its earlier result was elided or folded. This is the main sign that trimming cost the model information.

### Per turn
- outcome, number of LLM calls and tool calls, duration
- stop-blocked retries, steers received mid-turn, approvals asked and denied
- context-overflow recoveries, rebases

### Calibration
- characters per token, per model, as a running ratio of prompt characters sent to prompt tokens the provider reported. Used only by the estimate in section 3.

## 3. The shadow baseline (estimated)

For every replayable parent call the daemon also advances a simulated **ordinary harness** doing the same work, and prices it. It reuses the linear-transcript model and `PrefixCacheSimulator` from `bench.rs`, fed with the real session instead of a synthetic one.

The simulated harness:
- sends the full tool list and system text on every call;
- keeps every user message, assistant message and **raw** tool output in an append-only transcript (a tool output is capped at a stated size, default 30,000 characters, as common harnesses do);
- keeps repeated file reads;
- compacts to a summary when the transcript reaches 80% of the model's window (the constants already in `bench.rs`);
- gets the provider's prompt caching with the same rules, the same TTL and **the real timestamps**, so an idle gap expires its cache exactly as it expires ours;
- produces the same output tokens as the real call (we cannot know otherwise; stated as an assumption).

Token counts for the baseline come from its characters and the calibration ratio. Two baselines are kept: `linear_cached` (the fair comparison, and the one the headline uses) and `linear_uncached` (an upper bound, shown small).

```text
actual = replayed parent usage + measured worker usage + routing and side calls
comparison = linear_cached parent replay + measured worker usage
estimated savings = 1 − actual ÷ comparison     (computed for cost and prompt tokens)
```

Workers are held at their measured usage in both totals. Measuring the effect of delegation itself requires running the same tasks directly and with workers.

Shown always with: the window, the number of calls and turns behind it, the list of assumptions above, and a warning when there are fewer than 50 replayed parent calls. A consistency test ties this code to the benchmark: feeding a benchmark scenario through the live recorder must give the benchmark's own linear numbers.

What the estimate cannot tell us: whether an ordinary harness would have taken the same steps. It prices the same steps under a different context policy. That is why section 6 exists.

## 4. Quality signals (measured proxies)

None of these proves equal quality. Together they show whether the mind is struggling.

| Signal | Reading |
|---|---|
| Turn outcomes | Share completed, blocked, failed, overflowed |
| Tool error rate | By tool |
| Edit failure rate | Hashline mismatch and drift per edit attempted |
| Verify pass rate | `verify_cmd` passes per run |
| Re-read after elision | Per elided output; should be near zero |
| Context-overflow recoveries | Should be zero |
| Interventions | Steers and denials per turn |
| Cache health | Hit rate overall and on the first call after each rebase |
| Latency | Time to first token and turn duration, median and 95th percentile |

## 5. Storage, protocol and commands

- **Storage.** Records are append-only in the tenant's own aeXistence store, in a History the daemon owns for telemetry. It is never mounted, never listed among shards, never searched by recall and never materialised into a prompt. Raw records are kept 90 days (configurable); hourly and daily roll-ups are kept indefinitely. Totals survive a daemon restart (today's ledger starts from zero at every start; it is seeded from the roll-ups).
- **Overhead.** Recording and the incremental baseline step must cost well under a millisecond per tool call and a few milliseconds per LLM call, and must never fail a turn: any telemetry error is counted and swallowed.
- **Protocol.** `Request::AgathoReport { window }` with `window` one of `turn`, `hour`, `day`, `week`, `all` (there are no sessions in this agent; windows are spans of time) → `Response::AgathoReport { report }`. The report is a typed struct with sections `cost`, `cache`, `context`, `savings` (each figure tagged with its kind and, for estimates, the assumptions and sample size), `quality`, `latency`, `per_model`, `verified` (section 6, optional) and `notes` (data problems: unknown prices, small samples, telemetry errors). Capability `agatho.v1`. Golden fixtures.
- **CLI.** `agd agatho [--window W] [--json]`.
- **Golem.** `/agatho [window]` opens an overlay (default window `day`):

```text
 agatho · day · 41 calls · 9 turns                          w window · y copy json · q close

 COST                                   CACHE
   billed            $0.0412              hit rate           71%
   input             182k tokens          after a rebase     38%
   cached read       448k tokens          rebases            2 (ttl 1 · threshold 1)
   output            9.1k tokens

 SAVINGS  est. vs an append-only harness with caching
   cost              −64%   ($0.0412 vs $0.1140)
   input tokens      −58%
   based on 41 calls; fewer than 50, treat as indicative
   assumptions: same steps and outputs · raw tool output capped at 30k chars · compaction at 80%

 CONTEXT                                QUALITY SIGNALS
   tool output trimmed   312k → 41k chars   turns completed      9 of 9
   re-read after trim    1 of 23            tool errors          3 of 57
   overflow recoveries   0                  edit failures        0 of 6
                                            verify passed        4 of 5
                                            interventions        1

 LATENCY                                VERIFIED
   first token   0.9s median · 2.4s p95     none yet: run `agd eval` (see docs)
   turn          14s median · 51s p95

 notes: price unknown for syn:small:text, cost uses the default rate
```

Keys in the overlay: `w` cycles the window, `y` copies the report as JSON, `j`/`k` scroll, `q` or Esc closes. Estimated figures are visibly marked; a verified result, when present, is shown with its date, model, task count and interval.

## 6. The experiment (verified)

A separate chunk (plan item H3, now `agd eval`); this spec fixes its shape so `/agatho` can show its result.

- **Two arms, same model, same tools, real provider calls, real bills.** Arm A is agathodaemon as it runs. Arm B is a plain append-only loop in this repository: same provider dialect, provider caching on, no elision beyond the stated cap, no rebase, no tiers.
- **Tasks with a check.** Each task has a repository state, a prompt and a command that decides pass or fail. Start with a small local suite and the SWE-bench smoke set already under `tools/`.
- **Repeats.** Each task runs several times per arm; the report gives solve rate, cost, tokens, calls and wall time per arm with bootstrap confidence intervals, and the difference between arms with its interval.
- **The claim.** "X% cheaper with no quality drop" is supported when the cost interval excludes zero and the solve-rate difference interval is within a stated margin (default: arm A no worse than 3 points below arm B). Otherwise the report says what it does show.
- The latest result file is read by the daemon and returned in `report.verified`.

### 6.1 A retention curve, and two more arms (added 2026-12-02)

From `docs/research/2611.39952-active-vision-transformers.md`, ideas 1, 6 and 7.

- **Retention curve.** Arm A is run at several context budgets (for example 100%, 50%, 25% and 12% of the model's window given to the mind). The report gives, per budget, the solve rate **relative to arm B at full context** and the cost relative to arm B: a curve, not one number. The headline claim is then stated as "at budget X we keep Y% of the solve rate for Z% of the cost", and the curve shows where quality starts to fall.
- **Memory carried against memory reset.** For task sets that come in sequences on one project, arm A runs twice: waking with what it learned on the earlier tasks, and starting each task fresh with the same brief. This answers whether the long-lived memory helps, and on which kinds of task.
- **Damaged memory.** Arm A again, with a share of its remembered facts made stale or removed before the task (files changed behind its back, a remembered decision reversed). Measured: does it notice and re-check, or act on the stale fact; and the solve rate against the undamaged run.
- Every arm is recorded in the result file with its settings, so `/agatho` can show the curve and the comparisons, each with its sample size and interval.
- Runs spend real tokens. The command prints an estimate (calls, tokens and cost from the task count, repeats and budgets, using the catalogue prices) and asks for confirmation before it starts, unless `--yes` is given; `--dry-run` prints the plan only; a spending cap (`--max-usd`) stops the run when reached and reports what was completed.

## 7. Tests and acceptance

- A scripted session with fixed usage, tool outputs and timestamps produces an exactly expected report (every measured field).
- The consistency test of section 3 against `bench.rs`.
- Idle gaps expire the baseline's cache as well as ours (a session with a gap longer than the TTL).
- Totals and roll-ups survive a restart; the 90-day cut keeps roll-ups.
- **No content in telemetry:** a session whose prompt, reply, tool arguments and tool output all contain a marker string; the marker appears nowhere in the telemetry History or in any report.
- Telemetry failure injected: the turn completes and `notes` reports the error count.
- Overhead: a benchmark-style test bounds the per-call recording time generously.
- Unknown price for a model sets `pricing_known = false` and adds a note.
- Golem: overlay rendering at 100×30 and 80×24 with each section, the small-sample warning, the `est.` marking, an empty report, and a verified block; keys; text snapshot `agatho.txt`.
- Hosted profile: the report works in client mode.
- Both workspaces build without warnings; all tests and the smoke script pass; existing golden files unchanged.

## 8. Notes for the implementer

- Where this spec and the code disagree on a detail, stop and report rather than inventing. In particular, say precisely which fields of section 2 the engine can supply today and which need a new hook.
- Do not change what is sent to the model. Measurement must not alter behaviour.
