# A question that joins recent failures and changes in explanation

The [protocol](invention-protocol.md) was fixed at `7e1ca47` before scoring.
The [full replay](invention.txt) includes training selections, every
control, normal and shifted periods, and per-stream comparisons.

The learner chose this rule for a forecast already judged low risk.

> Withhold if at least five of the last sixteen checks failed **and**
> at least one of the last four checks needed more than two input fields
> to explain the observations available at dispatch.

The second clause concerns the smallest surviving explanation at a past
check. It says nothing about the actual number of fields in the hidden
generator. Neither clause uses the outcome of the check about to be made.

## What was supplied and what was learned

The host supplied the earlier eight trust signals, an error bit for
completed checks, four window lengths, positive count thresholds, the
two-question limit and the utility. This generated 278 candidate
questions and 38,503 unordered pairs. The learner selected the signals,
windows, thresholds and connective. The fitted Aessence concept is true
only for reply code 3. This is bounded composition in a supplied grammar.

All searches used the same 13,453 paid training checks from the trust
study. Each trial was scored on the audited forecast. At evaluation
time every candidate in the current low-risk menu was scored before
the first one was checked. The extra computation for search is separate
from the observation budget.

| Search | Training utility | Rule for withholding |
|---|---:|---|
| Current signals only | 11,209 | At least six errors in sixteen checks |
| Add error history | 11,236 | At least two errors in eight and five in sixteen |
| Best single question | 11,221 | At least five errors in sixteen |
| Full pair search | 11,263 | At least five errors in sixteen and a wider explanation in four |

For each joint reply code the release score is the number of rows
minus three times the number of errors. Withhold exactly when that
score is negative. This gives the optimal truth table for that pair,
breaking zero ties by release. The implementation uses packed column
intersections. A scalar oracle enumerates tables and scores individual
rows on small fixtures. Debug builds replay the exported concept on
each original training snapshot.

## Fresh streams

Each row aggregates 32 streams. The original schedule changes for 96
episodes at once. The short schedule changes three times for 32 episodes
each. A correct release earns one, an error costs two and withholding
earns zero. All policies share the same one audit per nonempty menu.

| Condition | Fixed release | Previous trust | Error history | Best single | Full pairs |
|---|---:|---:|---:|---:|---:|
| Stable | 106,451 | 106,451 | 106,451 | 106,451 | 106,451 |
| Three fields, long | 90,225 | 89,509 | 89,864 | 89,857 | 89,953 |
| Unrestricted, long | 56,835 | 67,568 | 67,233 | 66,638 | 67,808 |
| Three fields, short | 90,919 | 90,119 | 90,540 | 90,444 | 90,618 |
| Unrestricted, short | 57,090 | 61,758 | 60,692 | 58,146 | 62,535 |

On the long unrestricted schedule, pairs beat single questions on
29 streams and lost on three. Against the error-history pair control
they won 22, tied two and lost eight. On the short unrestricted schedule
they beat single questions on all 32 streams and the error-history
control on 29. The full rule earned 4,389 more points than the best
single question there. It released 4,845 more correct answers and
228 more errors.

This was principally a recovery benefit. On the short unrestricted
schedule, pairs gained 4,630 points over the single question during
normal periods and lost 241 during disruptions. On the milder three-field
changes, fixed release still won on total utility. A different cost for
errors can change the ranking.

## Did the new question add information?

A post-run diagnostic let an oracle see every evaluation answer and
choose one fixed action per original eight-bit context. In each context
it takes the larger of zero and the total release score. A second oracle
can also split each context by the new rule's answer. These computations
never enter fitting. The original scores were replayed unchanged.

| Condition | Old contexts receiving both decisions | Contexts with strictly better oracle score | Original ceiling | Refined ceiling |
|---|---:|---:|---:|---:|
| Stable | 0 of 4 | 0 | 106,451 | 106,451 |
| Three fields, long | 24 of 83 | 4 | 90,299 | 90,328 |
| Unrestricted, long | 45 of 93 | 14 | 68,911 | 69,446 |
| Three fields, short | 28 of 77 | 4 | 90,935 | 90,947 |
| Unrestricted, short | 42 of 86 | 5 | 67,556 | 67,614 |

On these samples some previously identical contexts benefited from
different actions. The learned policy itself stayed below the old
hindsight ceiling on all four changing conditions. A better partition
can help even when the agent has yet to learn which distinctions matter
most. These results concern one synthetic family and one feedback policy.

## Replay

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example invention | diff -u studies/invention.txt -
nice -n 19 ionice -c 3 cargo test --locked --offline -j1 --all-targets -- --test-threads=1
```
