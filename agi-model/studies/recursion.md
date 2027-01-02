# When does a judgment become a useful question?

The [protocol](recursion-protocol.md) was fixed at `2036b0b` before scoring.
The [full replay](recursion.txt) preserves all conditions, selection
scores, dependencies, paired outcomes, paid-row scores and abstentions.

The learner now reuses a discovered Boolean concept as an argument to
another one. Each new layer can combine a previous judgment with a
primitive question or another earlier judgment. Every decision is made
from observations available before feedback. Only the first eligible
forecast is checked. The other answers are visible to the scorer alone.

## What the agent selected

There were 13,453 training checks and 6,676 separate validation checks.
The learner fitted Boolean functions on 278 primitive questions and
retained up to eight distinct output vectors per layer. It selected the
29th candidate out of 32 by validation utility. Its four steps reduce to
the following decisions. Counts refer to completed checks, most recent
first.

1. Withhold if at least one of the last 16 checks had a prior history
   containing at least six errors in 16 checks, **and** at least three
   of the last eight required more than two fields.
2. Also withhold if at least four of the last eight forecasts failed.
3. Cancel withholding if at least three of the last four forecasts
   survived allowing one additional field.
4. Also cancel withholding if both of the last two forecasts survived
   that expansion.

These conditions refer to how the learner explained its observations.
The host supplies the original signals and the search grammar. The
learner chooses questions, dependencies and truth tables. The policy
cannot see the generator's actual field count.

Every retained step is an Aessence concept. The selected graph contains
five distinct primitive questions. Compiling it enumerates their 32
Boolean assignments. A reason for releasing the forecast can be as small
as one reply, such as a positive answer to the last stability question.
This explains the policy's answer, not the truth of the world forecast.

## Utility on new streams

Each row aggregates 32 streams. Correct releases earn one, errors cost
two and withholding earns zero. The first six columns of scores in the
archive are controls. All policies see the same inputs and paid replies.

| Condition | Fixed release | Original | Refit | Flat 32 | One per layer | Eight per layer |
|---|---:|---:|---:|---:|---:|---:|
| Stable | 106,484 | 106,484 | 106,484 | 106,484 | 106,484 | 106,484 |
| Three fields, long | 91,531 | 91,360 | 91,267 | 90,866 | 91,368 | 91,212 |
| Four fields, long | 70,104 | 70,126 | 70,105 | 70,040 | 70,120 | 70,069 |
| Five fields, long | 57,444 | 67,621 | 66,708 | 67,229 | 67,761 | 67,412 |
| Three fields, short | 91,340 | 90,968 | 91,202 | 90,427 | 91,008 | 90,983 |
| Four fields, short | 70,983 | 69,479 | 69,215 | 68,940 | 69,796 | 69,488 |
| Five fields, short | 57,461 | 62,867 | 60,282 | 62,062 | 63,682 | 62,817 |

The original rule used training checks alone. Refit used the same
single-layer search on training and validation together. Flat 32 and
the recursive searches used validation for selection. The two recursive
searches retained four and 32 candidates respectively. Their use of
feedback is matched. Search cost and program size differ.

The eight-wide search beat flat 32 in total utility in all six changing
conditions. Against refitting it won three and lost three. The narrow
search beat the eight-wide one in every changing condition, despite
receiving a lower validation score (5,673 versus 5,702). It improved
over the original on five of six, losing six points on the long four-field
streams. The narrow and wide policies share the same training data and
the narrow policy had fewer candidates to select from.

The four-field schedules were absent from fitting and validation.
For the long schedule the wide policy beat flat 32 by 29 points but
split the streams 16 wins to 16 losses. Fixed release beat both on
both four-field schedules. This is weak evidence for transfer to an
unseen disruption.

On short five-field disruptions, the narrow policy improved over the
original by 815 points. It released 39 more correct answers and made
388 fewer errors. It beat the wide selection in 29 streams, tied twice
and lost once. The result does not establish that narrower search
always works better. The conditions share a generator and reuse seeds
within a schedule.

## Does each additional step help?

After selection, a diagnostic scored each intermediate reply as if it
were the final withholding judgment. The table shows the narrow program.
The diagnostic did not change which root was deployed. All original
benchmark rows were reproduced after adding it.

| Five-field schedule | Step 1 | Step 2 | Step 3 | Step 4 |
|---|---:|---:|---:|---:|
| Long | 67,621 | 67,908 | 67,803 | 67,761 |
| Short | 62,867 | 63,301 | 63,703 | 63,682 |

Further composition can undo a useful judgment. Choosing depth using
only past evidence remains an open problem. A future test should charge
for extra validation checks and compare against keeping the earlier
decision when the evidence for changing it is weak.

## Implementation checks

An independent scalar search enumerates the competing truth tables and
compares entire ordered layers on small fixtures. The packed search
masks padding, compares output vectors only within training, and keeps
distinct intermediates even if a different one wins validation. Compaction
retains a shared dependency once. Debug builds replay the training
scores and the selected validation score. The example compares the
compiled and stepwise decisions for every evaluated candidate.

```sh
nice -n 19 ionice -c 3 cargo run --offline --locked -j1 --example recursion | diff -u studies/recursion.txt -
nice -n 19 ionice -c 3 cargo test --offline --locked --all-targets -j1 -- --test-threads=1
```
