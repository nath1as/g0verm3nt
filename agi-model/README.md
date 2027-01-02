# Aessence model for xenosynthesis

This Rust crate runs a small, revisable Boolean model and selects observations
under a budget. Aessence supplies the language, concept representation and
recursive rule learner. This crate owns the decision about what to inspect
when several predictions matter. It is an independent Cargo workspace
inside xenosynthesis. SynthSapience keeps an aeXistence journal. Its
optional terminal conversation uses a local language model.

## Talk to SynthSapience

From `agi-model` on Linux, run

```sh
nice -n 19 ionice -c 3 cargo run --release --locked --offline -j1 --bin talk
```

Start with a sentence in your own words. For example, try “I think a
question can change while its wording stays the same. Ask me for a case
that would help you distinguish the two.” The model can ask a follow-up
and propose a lesson. Review the proposal before you keep it.

| Command | Effect |
|---|---|
| `/ask [topic]` | Invite a specific question about an unresolved distinction. |
| `/think [focus]` | Reconsider the last exchange, including the last reading, and look for another explanation. |
| `/remember TEXT` | Save your own statement in the current scope. |
| `/learn` | Accept the pending lesson before the next turn. |
| `/learn TEXT` | Save your edited version with the current source labels. |
| `/memory` and `/forget ID` | List lessons or withdraw one and clear the session. |
| `/find TERMS` and `/read FILE` | Search an allowed folder or read the start of a relative file. |
| `/web QUERY` | Immediately send the query to DuckDuckGo, with English Wikipedia as fallback. Read up to four search snippets. |
| `/wiki TITLE` | Immediately request the named English Wikipedia article and read up to 3,500 characters of paragraph text. |
| `/sources` | Show the latest excerpts and their origins. |
| `/teach ID` | Run the grounded switch learner below in this same journal. |
| `/clear`, `/help`, `/quit` | Clear the session, list commands or unload the model and exit. |

### Local runtime and reading permissions

The terminal looks for the local Ollama `qwen3:8b` model files. Ollama
need not be running. Use `SYNTH_GGUF` to point to a different local chat
GGUF. Install a recent `llama-server` with Unix socket support and
`curl`. The launcher prefers `/usr/bin/llama-server`, then searches PATH.
`SYNTH_SERVER` overrides that choice. It starts lazily on the first chat
request and communicates over a private Unix socket.

Without `--files`, the model has no local document search. Grant a
specific folder containing material you want it to consult. For example,
after building the release binary, run

```sh
nice -n 19 ionice -c 3 target/release/talk --files studies --scope research
```

The model can search that folder directly. Use a trusted, stable directory.
Search skips hidden paths, symlinks, common secret filenames and files over
512 KiB. It examines up to 2,000 entries and takes up to four 1,200-character
excerpts. Direct reads take the first 3,500 characters of an allowed text
file. This filter cannot recognize every secret. A new reading starts a
fresh conversation context so that an earlier topic does not affect the
reading. Use `/think` to follow up with the same excerpts.

The model can propose a public search in conversation. The terminal shows
the query and requires an explicit yes before sending it. Inspect the
query for private details. Search providers receive the query, not the
whole chat. The explicit `/web` and `/wiki` commands authorize their own
requests. No arbitrary result links are opened. After a search, the
response can use excerpts but cannot request another action in that turn.

### What learning means here

The last three short exchanges are available in memory during the session.
Only approved lessons and explicit teaching events go into the local
journal, by default `state/chat` under scope `local`. Change this with
`--state DIRECTORY --scope NAME`. Use matching settings to reopen a
previous switch session. Run one process per directory at a time.
Journal entries are plaintext. Withdrawal removes a lesson from active
recall and preserves the historical event on disk.

Dialogue retrieves up to six lessons by word overlap and recency. A lesson
can record the labels of consulted sources. Those labels do not establish
that every claim follows from them. Use `/sources` to check. The model
can draw unsupported conclusions or miss relevant information. Saved
testimony stays separate from direct measurements, formal proofs and the
weights of the language model. `/teach` trains the four-input learner.
The conversation can see its most recent verified definitions. A text
proposal cannot supply a switch observation.

## Teach SynthSapience 0.1

Think of a yes/no rule about four switches. Run this from `agi-model`.

```sh
nice -n 19 ionice -c 3 cargo run --release --locked --offline -j1 --bin synth -- state/demo switches --teach 1
```

For the first lesson, answer yes when both rightmost switches are on.
For the second, run with `--teach 2` and answer yes when both leftmost
switches are on. For the third, use `--teach 3` and answer yes when
exactly one earlier rule holds. The model picks the switch settings.
Only your answers reach the learner. Press `q` and repeat the same command
to resume. Each complete lesson costs 16 replies. Choose another directory
or scope to start independently.

The classifier trains locally on CPU. After twelve readings it freezes
a proposal. After all sixteen the learner records whether that proposal
matched every reading and looks for a sufficient composition. A failed
proposal still leaves sixteen valid observations. A verified predicate
can become an argument to later questions. Older tasks remain queryable,
with the most recent eight complete definitions active for learning.

### Programmatic use

Without `--teach`, the process reads one JSON command per line and
returns one object containing `ok` or `error`. Here is a fresh session.

```sh
target/release/synth state/demo other <<'EOF'
{"op":"begin","id":1,"budget":16}
{"op":"answer","revision":1,"input":0,"value":false}
{"op":"status"}
{"op":"assess"}
{"op":"explain","input":7}
EOF
```

* `begin` requires a new integer task ID, a budget of 1 through 16 and no
  unfinished task. Each reply consumes one unit. Copy the current
  `revision` and `next.input` into `answer`. Stale or off-menu answers
  are rejected. `next.yes` and `next.no` count binary explanations.
  When `audit_fields` is set they instead count half votes from raw
  field supports as the learner tests the remaining assumptions.
* `assess` separates observations, answers conditional on the active
  binary grammar and empirical classifier forecasts. `explain` reports
  sufficient raw grounds when available. `null` means open.
* `{"op":"proposal","id":1}` shows the classifier's frozen table when
  available. `{"op":"definitions"}` lists learned questions. Argument
  zero is the low bit of the operation table index. A missing operation
  means no unique portable operation was established.
* `{"op":"evidence","id":1}` returns active readings in acquisition order.
  `{"op":"withdraw","id":1,"input":0}` removes a reading from active use,
  without refund, then recomputes affected definitions and proposals.
  The original events remain in the journal. Withdrawal is logical and
  cannot erase a disclosure from disk.

Use one private local directory per journal and keep the field order
and semantics stable within each scope. The journal stores versioned
events and reconstructs derived state on open. The model has no network
dependency. The implementation and limits are described in the
[transfer study](studies/synthesis.md).

## Two different questions

* `Model::seek_from` asks where another observation could distinguish the
  nearest competing rules. When the current ceiling on relevant fields
  has settled the menu, it looks for the smallest wider family that can
  disagree.
* `Model::focus` asks which affordable observation could change the answers
  we care about. It tests both replies on isolated copies, including what
  else might reopen if the current rule is wrong. The host chooses the
  allowed measurements, their costs, the budget and the goals at stake.

For each eligible offer, sum the stakes of goals whose two forecasts
differ. A definite answer versus an open one counts. For ties, prefer
the greater stake with **opposite definite answers**, then lower cost,
shorter duration and the lowest input number. Return no plan if no
affordable offer distinguishes a positive-stake goal. A goal with the
same result on both branches contributes zero, even when both branches
change the current forecast. The report still shows that change.

The score measures potential impact under the current assumptions.
It is neither the probability of being right nor a guarantee of
improvement. This is one observation of lookahead. A useful sequence
can be missed when its first observation has no immediate effect.

## Run

Use sibling checkouts of `xenosynthesis`, `aessence` and `aeXistence`.
With cached dependencies, run from this directory.

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example attention
nice -n 19 ionice -c 3 cargo test --locked --offline -j1 -- --test-threads=1
```

The example has two fields. Inputs 1 and 2 have negative readings. Under
a one-field assumption both 0 and 3 are predicted negative. A positive
answer at 3 forces two fields and reopens input 0.

| Available | Reserved | Selected check | Reason |
|---:|---:|---|---|
| 5 | 0 | 0, cost 4 | Resolves the higher-stake target directly |
| 5 | 4 | 3, cost 1 | Can still challenge the prediction at 0 |
| 5 | 5 | None | Neither observation is affordable |

Budget and stake affect attention only. Plans never spend resources or
write labels. After an independent reading, call `observe` to get the
previous forecast, whether this is new evidence and the old and new
field counts. Repeated readings receive no extra credit. An opposite
reading for the same input requires scope revision. The host keeps
provenance and uses `Model::replay` on active observations after a
withdrawal. Callers must replan when evidence, goals or resources change.

`observed` queries direct evidence. `predict` queries consensus at the
working ceiling. `predict_at` checks how far it survives wider assumptions.
`concept` exports a total forecast as an immutable Aessence concept. The
host must invalidate dependents after the supporting model changes.

## Carrying a question across turns

An `Agent` keeps a live model, a clock, a resource balance and active
intentions. Each intention gives one target a stake and an inclusive
deadline. The host supplies the initial history, recovery per tick,
protected reserve and the opportunities to measure. An opportunity
specifies inclusive start times and a positive duration.

1. Call `plan` with the current menu of up to 16 windows. A future
   start recommends waiting. Advance the clock and plan again.
2. Call `start` with a due proposal and the same menu. This charges
   once and returns a ticket with the forecast at dispatch. A change to
   the agent or menu invalidates the proposal.
3. Call `advance` as time passes. Recovery continues during a measurement.
   Call `resolve` with the ticket and the host's reading once ready, or
   `abandon` to end the wait without a reading or refund. Only one
   measurement can be pending.
4. Moving past a deadline freezes the decision. A later reading changes
   the live model. Withdrawing evidence rebuilds the model and preserves
   the dispatch forecast and past decisions. The host owns the scope and
   must abandon outstanding measurements if their source becomes invalid.

`First`, `Inquiry` and `Focus` choose among immediately feasible actions.
`Deliberate` compares stopping with up to two measurements, using the
earliest feasible start in each window. It can choose different follow-up
questions after opposite replies. Each node maximizes the lower branch
score, counting twice the stake for a direct observation, once for a
conditional answer and zero for an open one. Ties favor lower worst
cost, then stopping, earlier completion, earlier start and lower input.
The host replans after feedback. This bounded search can miss better
schedules. `AssumeRecovery` varies the planning forecast independently
of physical resources.

The [turn study](studies/turns.md) measures where this helps and includes
an independent scheduling bound. Run `cargo run --locked --offline -j1
--example turns` to replay it.

## Learning when to question a forecast

Keep a `Reflection` across episodes of a comparable task. It uses a second
Aessence model to predict which definite inferences deserve review.
The [reflection study](studies/reflection.md) reports both the learned
rule and a counterexample to its transfer.

* `memory.assess(agent.model(), input)` returns a forecast, six bits
  describing the reasoning behind it, past check and error counts, and
  an optional risk judgment. Observations and open answers have no
  inference to check. `Reflection::SIGNALS` names the bits in order.
* `agent.plan_review(&memory, &windows)` ranks feasible checks by high,
  unknown and low risk, then menu order. This policy treats checks as
  equally important. Dispatch through `agent.start`. Changing or dropping
  the memory before dispatch invalidates the proposal.
* To learn from any policy, call `memory.resolve(&mut agent, &ticket,
  answer)` once the reply arrives. The ticket captures the forecast and
  its reasoning at dispatch. Call ordinary `agent.resolve` to leave the
  memory frozen. Only the host's reply can update the world.
* Keep the returned receipt with its supporting history. If the check
  becomes invalid, `memory.forget(&receipt)` removes its contribution
  once. A world withdrawal alone preserves the historical check. The
  host must remove affected checks if their premises were invalid.
* `memory.reasons(signature)` returns all smallest masks sufficient
  for the current risk judgment across all 64 possible signatures.
  Each selected bit takes its value from the signature. An open judgment
  returns `None`. `memory.model().concept()` exports a snapshot when every
  signature has an answer. Reassess after revision.

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example reflection
```

## When the risk judgment itself fails

`Reliability::new(&memory)` monitors a stream with a frozen reflection
model. It keeps recent outcomes for the whole stream and separately for
each minimum sufficient reason for low risk. A reason includes both a mask
and the values that matched. Direct observations remain available through
`predict`. An inference needs a low-risk judgment and at least one trusted
reason. The original model's predictions stay available for inspection.

Use `monitor.plan(&agent, &windows, true)` to prioritize rechecking a
suspended reason. Pass false for ordinary menu order. Dispatch via
`agent.start`, then use `monitor.resolve` when the reply arrives. The
returned `Audit` contains the dispatch context and actual forecast error.
Multiple agents may have checks outstanding. New feedback invalidates
unstarted proposals. Histories follow receipt order.

`Trust::fit(&memory, &audits)` learns a reporting policy from completed
audits of that reflection revision. `rule.assess(&monitor, model, input)`
separates direct training labels, inferred judgments and the pooled
fallback. `rule.predict` applies this policy to inferences. Use the same
reflection instance when starting a monitor on a fresh stream.

Keep the tickets, active training ledger and world provenance in the host.
`monitor.forget(&ticket)` removes a retained check from every history and
marks its audit withdrawn. Expired checks stay outside the rolling window.
When evidence is invalidated, remove affected audits from the ledger and
rebuild fitted snapshots. The host chooses which streams to pool.

Read the [monitor study](studies/reliability.md) and
[learned policy comparison](studies/trust.md) before choosing a policy.
The experiments use different seeds. Run both from this directory.

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example reliability
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example trust
```

## Discovering questions about recent reasoning

`Invention::fit(&memory, &audits, SearchSpace::Pairs)` searches the
current signals and counts of earlier signals over recent checks. The
training score rewards a correct release by one point, penalizes a wrong
release by two and leaves withholding neutral. The learner chooses up
to two questions and fits their Boolean combination. A single question
or a constant can win.

* `questions()` gives the chosen arguments in order. `Question::SIGNALS`
  names the bits. Only completed checks can supply the error bit.
* `concept()` exports an Aessence concept over the replies. A true
  answer withholds the forecast. `table()` encodes the same function,
  with the first question in the low bit of each input code.
* `predict(&monitor, model, input)` applies the rule without changing
  the world or buying evidence. Direct observations remain available.
  The host must keep checking withheld forecasts to keep learning.

At dispatch the monitor snapshots up to 16 completed checks in receipt
order. Fitting rejects withdrawn audits and snapshots containing a
withdrawn check. Rebuild dependent snapshots and rules after invalidating
their premises. Use a fresh monitor when starting another stream.

The [temporal question study](studies/invention.md) includes controls
for historical error counts and for the value of composition.

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example invention
```

## Reusing an invented concept

`RecursiveInvention::fit(&memory, &training, &validation, 4, 8)` grows
up to four layers with eight new concepts per layer. Give it separate
streams of completed audits. It rejects shared receipts, including ones
retained in a later check's history. Use separate underlying cases too.
The monitor cannot detect a host replaying the same case as a fresh check.

Every layer can ask questions about earlier judgments. Validation selects
one result across all layers. Only the steps required to compute that
result remain in `program()`. An `Argument::Learned(i)` refers to an
earlier step, whose reply can be used by multiple later questions.
`trace` returns the replies in order. Only the final reply controls whether
`predict` withholds an inference. The graph leaves the world model intact.

With at most ten distinct primitive questions, `compiled()` exposes one
Aessence concept over their replies. `reasons` returns all smallest masks
sufficient to force the decision, including the values at those positions.
The masks use the compiled question order. They explain a reporting
decision under all Boolean assignments, even assignments that overlapping
time windows might preclude. Larger programs still support prediction
and tracing. Refit after withdrawing any supporting evidence.

The [recursion study](studies/recursion.md) compares selection across
layers with a fresh flat fit and a flat search with the same number of
validation candidates.

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example recursion
```

## When to stop asking

Call `optimize()` once on a mutable `RecursiveInvention` to short-circuit
its subsequent predictions. This preserves the final judgment on every
assignment of up to ten primitive questions. No extra checks are needed.

For a separate calibration population, use
`Stopping::fit(&memory, &training, &validation, &calibration, depth, width)`.
Keep all three populations and their histories disjoint. Refit after any
withdrawal. Both `inspect` and `predict` take a mode, monitor, world and input.
`StopMode::Final` orders questions using calibration frequencies.
`Uniform` weights assignments equally. Both preserve the original answer.
`Step(i)` reports a zero-based intermediate judgment, `Selected` reports the
best fixed calibration step and `Adaptive` learns when to exit by prefix.
These last three can change which forecasts get released. `inspect` returns
the path mask and true bits for an eligible inference. That path suffices
for this policy and can be longer than a smallest reason.

The [stopping study](studies/stopping.md) found a speedup from exact
evaluation. Adaptive exits reduced aggregate utility for both programs.

## Limits

Inputs are bit masks over one to ten host-defined fields. One model
represents one stable question. The host must provide a consistent field
order and scope. No personal data or live measurements are needed to run
the examples. The attention replay test checks candidate scores and both branches
against independently rebuilding models for all 6,561 partial three-bit
histories. This tests implementation consistency. Real decision quality,
goal discovery and long-horizon resource management remain open.
