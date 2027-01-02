# Aessence model for xenosynthesis

This Rust crate runs a small, revisable Boolean model and selects observations
under a budget. Aessence supplies the language, concept representation and
recursive rule learner. This crate owns the decision about what to inspect
when several predictions matter. It is an independent Cargo workspace
inside xenosynthesis. SynthSapience keeps an aeXistence journal. Its
optional terminal conversation uses a local language model.

## Learn from a local teacher

Run a [question-driven distillation experiment](studies/distill/README.md)
with a local DeepSeek Coder V2 16B teacher and a Qwen3 8B student.
The student proposes four conditions. Aessence chooses six questions
adaptively. Golem trains an isolated output adapter and compares it
with fixed questions and the original student on six unseen cases.
The first comparison found no overall advantage for adaptive selection.

```sh
nice -n 19 ionice -c 3 golem synth --distill-question "Should I take my camera on a day hike?" --state ./camera-run
golem synth --apply-distilled 13 --state ./camera-run
```

You can also [teach with sufficient reasons](studies/teaching/README.md).
Supply six examples and name the fields that suffice for each answer.
Golem can then explain a covered answer without running inference.
The study tests the adapter separately, including changes to field order
and wording.

In [learning local reasons](studies/local-reasons/README.md), the
student chooses six questions and proposes which facts might suffice.
You can review its proposals without loading a model. The replay shows
the smallest reasons supported by your replies and leaves disagreements
open. The neural edit lost accuracy in this trial.

```sh
target/release/talk --review-teaching studies/local-reasons/crossing-review.json 7
```

[Composing reviewed concepts](studies/composition/README.md) lets a
settled answer become an argument in another question. The learner
replays the source reviews and reports which observations support
each conditional prediction. A third-generation example shows what
remains undecidable with the available questions.

```sh
target/release/talk --compose-teaching studies/composition/inspection-checks.json
```

[Relevance and importance](studies/attention/README.md) asks what a
question could settle and what choosing it now would cost another
goal. The planner accepts goal weights and a question budget. It can
also remove reviewed concepts from a training prompt when the remaining
concepts can express every surviving rule.

```sh
target/release/talk --focus-teaching studies/attention/priority.json
```

[Questioning priorities](studies/priority-review/README.md) lets the
planner spend one turn clarifying what matters. The host can declare how
many independent tasks share an interest. Confirmation changes the
planner's priorities and leaves the evidence about the task intact.

```sh
target/release/talk --focus-teaching studies/priority-review/prefix.json
```

## Talk to SynthSapience

For the Golem interface, build the release learner in this directory
and Golem in the sibling workspace. See [Golem setup](../golem/README.md#local-synthsapience).
Run `golem synth`, press `i` and type a message. The two interfaces use
the same default journal when the standalone program runs here. Close
one before opening the other. The Golem session carries one conversation
and shows replies and sources. Golem keeps its own slash commands.

For the standalone terminal with manual memory controls, run

```sh
nice -n 19 ionice -c 3 cargo run --release --locked --offline -j1 --bin talk
```

Talk normally. For example, try “I use the term seravil in my own
vocabulary. Ask me what it means.” When asked, answer “A brass key
passed from teacher to student.” End the session with Ctrl-D. Restart
it and ask “What does seravil mean?” No training command is required.

The model decides whether to ask a question, consult a known meaning,
read a source, reconsider an alternative or answer. A separate decision
asks whether the latest statement or reading gives a definition worth
learning. This lets it learn and ask a question in the same turn.
It can miss a definition or misread a statement. Use `--no-learn` to
disable automatic acquisition for a session.

On ordinary turns the local model first classifies the request. When it
recognizes a request for its perspective or the limits of its knowledge,
it can check a stored meaning or revisit a reading. It leaves external
search and training off for that turn. Ask it what it is unsure about
and it will try to name a specific gap and a way to investigate it.
These are suggestions from the model. Acknowledging a previous answer
does not supply a new definition. The classifier can misread a message.
Use `--offline` to guarantee that public search stays off.

Numbered citations refer to the excerpts shown with that reply. The
host checks that the numbers exist. It does not verify that each cited
excerpt supports the claim.

When the only action left is to answer, the model generates just the
action and answer. If a local generation hits its token limit, the host
discards the draft and retries that single decision once with a shorter
response instruction. The retry keeps the same evidence and allowed
actions. It does not rerun searches or learning steps already completed.

### What changes when it learns

* The journal records the term, meaning, quotation and source. If the
  model first asked for a term from your message, the next answer can
  supply its meaning without repeating the name. The host checks that
  the quoted words occur together. Interpretation remains fallible.
* For a unique meaning, Rust fits a low-rank update to the local Qwen3
  output matrix using hidden states from the definition. A fresh decode
  gets just a fixed question about the term. The host keeps the learned
  weights only if the resulting text reproduces the meaning exactly.
  The original GGUF stays intact. A failed fit leaves the testimony in
  the journal and the prediction open.
* The agent can request a direct definition or use checked predictions
  as inputs to a further judgment. Competing meanings reopen the question.
  The planner runs separately so a trained phrase cannot bias unrelated
  generation through its weights. Interpretations can still be wrong.
  See [the weight experiment](studies/dialogue.md) for what was tested.

### Local runtime and reading permissions

The terminal looks for the local Ollama `qwen3:8b` model files. Ollama
need not be running. `SYNTH_GGUF` overrides the model path. Weight
training targets Qwen3 with a separate output matrix. Other architectures
may support ordinary chat only. Install a recent `llama-server` with
Unix socket support and `curl`. The launcher prefers
`/usr/bin/llama-server`, then searches PATH. `SYNTH_SERVER` overrides
that choice. Inference uses a private Unix socket. Switching between
chat, fitting and checking reloads the model to limit GPU memory use.

Without `--files`, the model has no local document search. Grant a
specific folder containing material you want it to consult. For example,
after building the release binary, run

```sh
nice -n 19 ionice -c 3 target/release/talk --files studies --scope research
```

Ask “What do my notes say about anticipation?” The model may search that
folder directly. Use a trusted, stable directory. Search skips hidden
paths, symlinks, common secret filenames and files over 512 KiB. It
examines up to 2,000 entries and takes up to four 1,200-character excerpts.
Direct reads take the first 3,500 characters of an allowed text file.
This filter cannot recognize every secret. The latest reading starts a
new context. Excerpts cannot authorize more reads or reach private recall.

In both interfaces the learner may search without stopping for confirmation.
Automatic queries use whole words from your current message in their
original order, up to 160 bytes. If a proposed title adds words from
memory, only matching words are sent. Messages containing an email sign
or path separators are excluded. This filter cannot identify all private
material. Use `--offline` for private conversations. It also disables
explicit web commands. The old `--public-search` flag is redundant.
The agent can revisit the previous excerpts locally for a follow-up.

Search reads up to four DuckDuckGo snippets with Wikipedia as fallback.
Wikipedia reading requests the plain-text introduction and uses up to
3,500 characters. A redirected title cites the resolved article.
If a request fails or finds nothing, the turn ends with
that outcome. No arbitrary result links are opened.

### Storage and manual controls

The last three short exchanges stay in memory. Journal entries under
`state/chat` and sparse weight checkpoints under its `weights-v1`
directory are private plaintext files. Use `--state DIRECTORY --scope NAME`
to separate contexts. Run one process per directory. The scope, receipt,
model path and file metadata bind a checkpoint to a particular use.
Withdrawal removes a term from active use and retires its adapter.
The historical event remains on disk.

In standalone `talk`, use `/memory` to inspect terms and notes, `/sources` to inspect excerpts,
`/forget ID` to withdraw a record, and `/clear` to reset the conversation.
`/help` lists optional manual controls. Explicit `/web` and `/wiki`
requests send their queries immediately. Manually saved notes remain
retrievable by word overlap and recency. Text never supplies a switch
observation or proof. The separate `/teach ID` exercise uses the
four-input learner below.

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
