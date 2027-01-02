# Can a reviewed concept help teach the next one?

**A reviewed answer can become an argument in a later question.**
In these trials the learner could express 42 more Boolean functions
per parent and avoided 98 wrong deductions across the new functions.
It also lost coverage on familiar tasks. Qwen's edited accuracy stayed
at 13/24. Adding a parent helped on Dispatch and hurt on Credentials.

## What persists

A review transcript is the reusable source. Each use replays all the
teacher replies across the unrestricted four-field domain. A single
remaining table qualifies. [Crossing](../local-reasons/crossing-review.json)
cost six direct replies and five scope reviews. [Relay](../local-reasons/relay-review.json)
cost six and six. Gallery still admits two conflicting tables and
cannot be used. No parent adapter or teacher model runs during replay.

Each target explicitly names its parents. The host matches all four
field names exactly, allowing permutation, and converts each complete
table to an Aessence concept. Parent selection and shared meanings
are supplied by the author. The planner considers all Boolean functions
of up to two arguments among the raw fields and reviewed concepts.
It prices distinct resulting tables once using the [six-question
objective](../local-reasons/README.md). Aessence Laws separately derives
answers and deletion-minimal sets of target receipts under this grammar.
These are conditional judgments. The parent's answer never counts as a
direct reply to the target.

A new review starts with only the target's direct teacher replies.
It can outlive the model that selected the questions. Its justification
is independent of that planner and of the earlier parent's forecasts.
A saved neural adapter depends on its specific inputs. Application
rechecks the target, complete parent transcripts, model and adapter.
A changed or withdrawn parent blocks the old adapter.

## Frozen comparison

The [protocol](protocol.md) fixes the lesson keys, eligible inputs,
controls and score before training. I answered each requested question
from those keys with the local teacher model disabled. The two Qwen3 8B
adapters for each target received the same six direct target labels.
The second prompt includes a computed parent answer on each input.
Both adapters replayed all 24 of their respective training examples.

| Task | Base raw | Base with parent | Edited raw | Edited with parent | Aessence correct / wrong / open |
| --- | ---: | ---: | ---: | ---: | --- |
| [Dispatch](dispatch.json) | 2 | 6 | 3 | 6 | 5 / 0 / 1 |
| [Reserve](reserve.json) | 3 | 4 | 5 | 5 | 6 / 0 / 0 |
| [Credentials](credentials.json) | 5 | 4 | 5 | 2 | 6 / 0 / 0 |
| [Odd](odd.json) | 2 | 1 | 0 | 0 | 0 / 6 / 0 |
| Total out of 24 | 12 | 15 | 13 | 13 | 17 / 6 / 1 |

On the two tasks defined using a parent the edited student improved
from 8/12 to 11/12. On Credentials the parent was irrelevant and the
student lost three correct answers. Every selected Odd training input
had even parity. Every held-out input had odd parity. That failure
exposes both the acquisition bias and the cost of a false premise.

| Edited prompts | Original | Reversed order | True/False inputs | Correct in all three |
| --- | ---: | ---: | ---: | ---: |
| Raw fields | 13 | 7 | 9 | 4 |
| With parent | 13 | 11 | 12 | 7 |

These are repeated views of 24 inputs. The [archive](runs.ndjson)
preserves every prediction before follow-up teaching. This is a small
synthetic study. No adapter was promoted into chat.

## Separating better questions from a larger rule family

Each parent gives 70 raw functions and 42 additional compositions.
We evaluated the six held-out judgments on every one of the 65,536
possible targets per parent. The middle row in each block retains
the original question order while changing what the learner can express.
Cells below show correct / wrong / open. All six-reply histories had
survivors, including those from excluded targets. No family was refuted
in this initial comparison.

| Parent | Planner / inference | 70 raw targets | 42 new targets | 65,424 excluded targets |
| --- | --- | --- | --- | --- |
| Crossing | Raw / raw | 408 / 0 / 12 | 192 / 48 / 12 | 192936 / 193488 / 6120 |
| Crossing | Raw / extended | 364 / 0 / 56 | 170 / 0 / 82 | 175594 / 176128 / 40822 |
| Crossing | Extended / extended | 372 / 0 / 48 | 218 / 0 / 34 | 181682 / 182272 / 28590 |
| Relay | Raw / raw | 408 / 0 / 12 | 194 / 50 / 8 | 192934 / 193486 / 6124 |
| Relay | Raw / extended | 358 / 0 / 62 | 184 / 0 / 68 | 170466 / 171008 / 51070 |
| Relay | Extended / extended | 380 / 0 / 40 | 234 / 0 / 18 | 185754 / 186368 / 20422 |

On the new compositions the extended grammar eliminated wrong
conditional predictions. Changing the questions as well increased
correct answers from 354 to 452 out of 504. Among the original raw
targets the extended learner still left 64 more judgments open
than the original learner across the two comparisons.

## Follow-up after grading

Two separate exploratory branches start from the same first six replies.

* **Scope reviews** ask whether facts suffice across every matching
  input. Dispatch and Credentials settled after six and three reviews.
  Dispatch left one unrestricted table even though the local two-field
  family was empty. After six reviews each, Reserve retained 24 possible
  tables and Odd retained 288. Only the complete reviews qualified
  as parents. Scope reviews can reveal held-out labels.
* **Extra questions** use the remaining four eligible settings. The
  learner first asks Aessence to split competing rules. When there is
  no split it checks a unanimous prediction, preferring a setting one
  bit from many observations. On Odd, inputs 3 and 4 narrowed the
  family to one table. Input 11 contradicted it. The learner withdrew
  all conditional answers and retained the nine teacher replies.
  After ten observations Dispatch still had two tables, Reserve and
  Credentials one each.

[Inspection](inspection.json) uses the newly reviewed Dispatch and
Credentials together, forming a third generation. The first six
answers were all negative. [Four more observations](inspection-checks.json)
left three rules. Inputs 7, 13 and 14 remain open. Tables 41088 and
49152 agree on every eligible input and disagree on all three.
The learner exposes these witnesses in `menu_obstructions`. Bit x
of a table is its answer at input x. The witnesses show why further
reordering of the same menu cannot decide these questions.

## Reproduce from agi-model

The first four commands use no model. An empty `answers` array starts
a new inquiry. Append requested `[input, boolean]` pairs in order.
Source paths resolve relative to the lesson file. After six replies,
`challenge` offers an optional extra check. Copy the `review` object
to a transcript for [teacher review](../local-reasons/README.md).
The reviewed file can become another lesson's source once complete.

```sh
nice -n 19 ionice -c 3 cargo build --release --locked --offline --bin talk -j1
target/release/talk --compose-teaching studies/composition/inspection-checks.json
target/release/talk --review-teaching studies/composition/dispatch-review.json 7
nice -n 19 ionice -c 3 cargo test --release --locked --offline -j1 --bin talk distill:: -- --nocapture
```

With the [local Qwen setup](../distill/README.md), fit an isolated pair
from exactly six replies in a new directory. This also writes the
initial `review.json`. Application displays the neural forecast.

```sh
nice -n 19 ionice -c 3 target/release/talk --compose-teaching studies/composition/dispatch.json --state ./dispatch-run
nice -n 19 ionice -c 3 target/release/talk --apply-composed studies/composition/dispatch.json ./dispatch-run 7
```
