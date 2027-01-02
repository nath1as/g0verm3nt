# What does misplaced importance cost?

In [one inquiry](priority.json) **all ten possible questions are relevant**.
Three of them are equally good openings. Starting with any of those
settles the intended goal in 62 of 112 possible worlds within three
questions. Starting with input 12 settles it in only eight, even with
optimal decisions afterward. A filter that discards only irrelevant
questions would keep all ten.

## Attention as a choice between uses of a finite capacity

The owner's hypothesis is that stupidity can arise when misplaced
importance captures cognitive power. A reasoner may follow every
inference correctly while devoting its abilities to something that
displaces a more important pursuit. The cost includes questions that
could have been answered with the same effort.

This implementation tests a narrow consequence of that idea. A subject
has interests and a finite number of observations. We supply the interests
as weights. We distinguish three questions.

* **Relevance.** Could this observation ever settle a valued judgment
  after some history of other available observations?
* **Importance now.** What could we still achieve after spending the
  next turn here? Compare the best continuation after each possible
  opening under the same evidence, interests and budget.
* **Misplaced importance.** How much of the intended objective is lost
  when a different priority controls the whole inquiry? Evaluate each
  policy on the same true interests, allowing its own history to unfold.

A question can be indispensable for a later combination yet worth
nothing on the last turn. Suppose a goal asks whether two unknown
bits differ. Knowing either bit alone leaves it open. With two turns
both observations matter. With one turn and a secondary goal asking
for the first bit, only asking for the first bit can settle anything.
The tests also check that the planner stops if no valued answer is
attainable. Future reuse or curiosity would need their own value here.

## Matched trials

The [protocol](protocol.md) fixes the scoring and controls. For each
of two [reviewed parents](../composition/README.md), take the 112
distinct functions expressible from the raw fields and the parent
under the two-argument grammar. Rotate the intended priority through
the six target inputs. This gives 1,344 episodes. Every policy used
exactly 4,032 observations in each experiment. Each entry counts
settled value, so higher is better.

| Policy | One valued goal out of 1,344 | One weight 10, others 1 out of 20,160 |
| --- | ---: | ---: |
| Intended priority | 638 | 6,632 |
| Equal weights | 198 | 2,970 |
| First available | 140 | 2,100 |
| Priority shifted to the next goal | 18 | 1,052 |

With one valued goal the shifted planner solved 620 fewer intended
goals than the correctly directed planner. It also did worse than
asking in a fixed order. The exact planner is expected to win on the
objective it optimizes. The size of the loss and the ordering of the
other policies are specific to these tasks. The shifted priority is
a chosen stress condition. This experiment neither learns a person's
interests nor measures human intelligence.

## Does omitting a concept help Qwen?

The separate GPU test kept the original six teacher replies fixed within
each lesson. Both Qwen3 8B adapters replayed their training inputs.
The selector uses only those training replies and the parent tables.
It chooses the smallest added prompt size that can still express every
surviving function. It uses no test scores. Raw and full predictions
are archived separately in [runs.ndjson](runs.ndjson).

| Fresh lesson | Parent selected | Edited raw | Edited full | Edited selected |
| --- | --- | ---: | ---: | ---: |
| Detour | Crossing | 5 | 5 | 5 |
| Captain | Relay | 6 | 5 | 5 |
| Sail | Crossing | 6 | 5 | 5 |
| Pair | None | 5 | 5 | 5 |
| Total out of 24 | | 22 | 20 | 20 |

The reference rule for Sail ignores Crossing, but another surviving
explanation still needs it. Removing it could silently eliminate a
rival. This is a reason for keeping it in symbolic inquiry. It offers
no guarantee that including its text improves a neural prediction.

| Context | Unedited | Edited | Reversed | True/False inputs | Edited correct in all three views |
| --- | ---: | ---: | ---: | ---: | ---: |
| Raw fields | 16 | 22 | 14 | 19 | 10 |
| All parents | 17 | 20 | 21 | 17 | 14 |
| Selected | 19 | 20 | 17 | 18 | 12 |

On the four earlier diagnostic lessons the selector omitted Crossing
for Credentials and kept the other three parents. This gives 16/24
versus 13/24 for either fixed treatment. That improvement did not
repeat on the fresh lessons. Across the 16 canonical settings of
each fresh task the added text fell from 2,398 to 1,798 UTF-8 bytes.
This measures prompt length only. It excludes review and planning work.
No latency, token billing or GPU savings are inferred. I also fitted
the selected Pair adapter separately and reproduced all 16 raw edited
predictions. No edits were applied to default chat.

## How to inspect and reproduce

From agi-model run

```sh
nice -n 19 ionice -c 3 cargo build --locked --offline --release -j1 --bin talk
target/release/talk --focus-teaching studies/attention/priority.json
nice -n 19 ionice -c 3 cargo test --locked --offline --release -j1 --bin talk attention:: -- --nocapture
```

The optional `focus` object gives a total budget from 0 to 10 and
six nonnegative integer weights for inputs 1, 2, 7, 8, 13 and 14.
Defaults are six turns and equal weights. Supply direct replies in
`answers` as distinct training pairs. The planner accepts prior
observations made under other interests. They count against the budget.
Changing priority never changes the evidence.

* `optimal` retains every tied opening in menu order. A null `next`
  means stop. If `refuted` is true the evidence has invalidated the
  grammar and the host declines to fit a focused adapter.
* `pivotal` gives two hypothetical tables that agree on the `prior`
  mask, disagree on the candidate and the goal, and allow at least
  one reply to settle the goal after that prior. No budget is assumed.
  The witness comes from an inclusion-minimal set of differing
  observations between rivals with opposite goal answers.
* `best` minimizes summed unsettled weight over equally weighted
  survivors and then summed calls. `forced` prices each opening with
  optimal continuation. `lost_weight` is the difference on the first
  criterion. At equal weight `excess_calls` gives the extra work.
  Divide totals by `tables` for expectations. All answers depend on
  the chosen family and the truthfulness of the supplied replies.
* `context` lists all minimum-cost masks over the ordered parent sources.
  A selected set must contain a complete support for each surviving
  table. Ties use the lowest mask. Parent removal applies to prompt
  text only. Source receipts are still checked on every application.

With [local Qwen](../distill/README.md) installed, fit only the chosen
context and replay an answer in a fresh directory.

```sh
nice -n 19 ionice -c 3 target/release/talk --focus-teaching studies/attention/pair.json --state ./pair-focused
nice -n 19 ionice -c 3 target/release/talk --apply-composed studies/attention/pair.json ./pair-focused 7
```

For the matched raw and full controls use `--compose-teaching` instead
with each of the four six-reply lesson files and a new output directory.
