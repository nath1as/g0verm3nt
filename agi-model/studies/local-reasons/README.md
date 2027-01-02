# Asking which facts suffice

**The student learned to ask more useful questions. The neural edit
regressed.** I answered the questions using rules fixed in advance.
DeepSeek was disabled. The learner saw individual yes/no replies.
The second trial let it ask whether a proposed reason always sufficed.
That distinction matters when interpreting the numbers below.

## Six ordinary questions

The original learner considers laws of up to two fixed fields. In
[Crossing](crossing.json) either a usable bridge or a usable ferry is
enough. Four fields matter globally. In any particular setting, two
facts suffice to decide. For example, a closed bridge and an invalid
ferry ticket suffice for no. A valid bridge pass and an open bridge
suffice for yes.

The new learner keeps all 678 four-field truth tables where each
setting has some sufficient set of at most two facts. For a common
reason across several surviving tables it may need more than two.
The planner tries every available question and both feasible replies
through the six-question horizon. It weights each admissible table
equally, minimizes the number of open judgments on the six goal inputs,
then on all inputs, then prefers a balanced split and menu order.
The goals are visible. Their answers are withheld.

We ran the [fixed protocol](protocol.md) against all 65,536 truth tables.
Each row uses the same local family for inference, changing only
question selection. Here are all 4,068 goals for the 678 in-family rules.

| Question selection | Correct | Wrong | Open |
| --- | ---: | ---: | ---: |
| Fixed six | 864 | 0 | 3,204 |
| Previous Aessence selector | 822 | 0 | 3,246 |
| Local planner | 1,558 | 0 | 2,510 |

On those same local questions the original global two-field inference
gave 1,692 correct, 546 wrong and 1,830 open. Some of these tasks
violate its stronger restriction.

For the other 64,858 tables, the local assumption itself is false.
Refuted counts whole tables. Open counts include withdrawn answers.

| Selection | Refuted | Correct | Wrong | Open |
| --- | ---: | ---: | ---: | ---: |
| Fixed six | 0 | 48,288 | 49,152 | 291,708 |
| Previous Aessence selector | 2,048 | 68,810 | 69,632 | 250,706 |
| Local planner | 0 | 95,722 | 97,280 | 196,146 |

All 64 possible reply histories to the local planner were compatible
with its family. Six questions could never expose a bad assumption in
this experiment. The teacher may be perfectly accurate while a
conditional answer is wrong.

## What happened to Qwen3 8B

The [archive](runs.ndjson) includes the three new lessons, six questions
per lesson, raw predictions, conditional answers, masks and presentation
audits. The two output adapters both replayed their fitting cases.
Agreement under the local bound licensed just one extra menu label
across three lessons. It settled 2, 4 and 2 of the six held-out inputs
on Gallery, Crossing and Relay respectively. All eight were correct.
The hybrid with expanded neural fallback scored 11/18.

| Neural predictions out of 18 | Original | Reversed fields | True/False inputs | Correct in all three |
| --- | ---: | ---: | ---: | ---: |
| Base | 14 | 15 | 13 | 11 |
| Six teacher replies | 11 | 14 | 9 | 4 |
| With one extra derived example | 11 | 13 | 9 | 4 |

The original-format scores went from 4 to 3 on Gallery, 4 to 5 on
Crossing and 6 to 3 on Relay. Fitting six correct labels gave no
assurance of transfer. The [earlier study](../teaching/README.md)
supplied sufficient reasons directly on different tasks. These scores
cannot establish a head-to-head advantage across studies. Adapters stay
in isolated experiment directories. Default chat weights are unchanged.

## Follow-up with teacher review

The [follow-up protocol](review-protocol.md) froze the adapters and
allowed six more yes/no questions per lesson. The learner proposed
subsets of at most two facts from its original observations. I checked
each proposal against the lesson's rule. A yes asserts that every
matching setting has the same answer. A no says an exception exists.
It does not say where. Only the teacher's actual responses constrain
the 1,024 tables compatible with the six observations. The local family
only ranks questions. The score for each proposal is its support among
survivors times the number of new settings a yes would cover. We rank
by local support first and unrestricted support second.

| Lesson | Reviews | Rejected | Newly settled out of 10 | Tables left |
| --- | ---: | ---: | ---: | ---: |
| [Gallery](gallery-review.json) | 6 | 2 | 9 | 2 |
| [Crossing](crossing-review.json) | 5 | 0 | 10 | 1 |
| [Relay](relay-review.json) | 6 | 1 | 10 | 1 |

The remaining Gallery ambiguity is input 7. A single local table
survives but another unrestricted table disagrees. The reviewed
learner leaves it open. These extra questions directly constrain the
original test inputs. **29/30 measures additional coverage with teacher
help.** It is ineligible as a blind prediction score.

The replay also checks every possible truthful four-field teacher.
Both rankings start at the same six ordinary questions. The unrestricted
ranking is an exploratory control that removes the local preference.

| Teachers | Ranking | Review questions | Newly settled | Entire table settled |
| --- | --- | ---: | ---: | ---: |
| 678 inside | Local first | 3,848 | 6,176 | 362 |
| 678 inside | Unrestricted | 4,060 | 4,916 | 70 |
| 64,858 outside | Local first | 388,984 | 196,116 | 340 |
| 64,858 outside | Unrestricted | 388,904 | 218,240 | 256 |

Neither ranking made a wrong deduction. Each retained the true table
through every review branch. This guarantee assumes truthful feedback
and a stable four-field world. The ranking trades coverage across rule
families. The finite enumeration does not scale directly to large
numbers of fields.

## Try it locally

Run from the agi-model workspace. Review reads only the transcript.
No model server, chat history or teacher model is needed.

```sh
nice -n 19 ionice -c 3 cargo build --release --locked --offline --bin talk -j1
target/release/talk --review-teaching studies/local-reasons/crossing-review.json 7
target/release/talk --review-teaching studies/local-reasons/gallery-review.json 7
target/release/talk --review-teaching studies/local-reasons/relay.json
```

With no input index the last command emits the next proposed scope,
all answers (null means open), survivor counts and all shortest masks.
Append an entry to the transcript's `reviews` array with the requested
`input`, `mask` and your Boolean `sufficient` answer. Replay after each
entry. Mask 5 keeps the values of fields 0 and 2. Mask 0 means every
setting. A changed question sequence is rejected. Keep the question
and field meanings fixed throughout a lesson.

To start your own lesson, copy the shape of [Gallery](gallery.json)
with an empty `local_answers` array. Use the command below with your
file. Append each requested pair `[input, true]` or `[input, false]`
in order. Prefixes print the next question without writing model state.
A complete six-answer file starts fitting and needs the
[local Qwen setup](../distill/README.md) and a fresh destination.
The standalone review command accepts a completed six-answer file
directly, so fitting is optional. Reviews are separate from neural training.

```sh
nice -n 19 ionice -c 3 golem synth --distill studies/local-reasons/gallery.json --state ./gallery-run
nice -n 19 ionice -c 3 target/release/talk --audit-teaching ./gallery-run
nice -n 19 ionice -c 3 cargo test --release --locked --offline -j1 --bin talk distill:: -- --nocapture
```
