# When does the learner know enough to stop?

A judgment can be settled while some of its arguments are still unknown.
In these experiments it was useful to learn which argument to ask first.
Learning when to replace the final judgment with an earlier one was less
reliable.

The [protocol](stopping-protocol.md) was fixed at `8457aa0`. The [full
replay](stopping.txt) includes every schedule, phase, score, paid row
aggregate and paired comparison. Each of the two [four-step programs](recursion.md)
used 13,453 training and 6,676 validation checks. They shared a further
13,410 paid calibration checks. These are simulated observations.

## A sufficient reason can end a computation

Suppose a policy withholds if both A and B hold. Reading a false A
settles the judgment. Even if B is usually true, the learner still needs
B whenever A holds. The empirical frequency of A affects the order of
questions. The truth table determines which answers suffice.

For a region of assignments with a common decision the remaining cost is
zero. Otherwise every decision tree must ask some free question first.
Its cost is the region's total weight plus the two child costs. Minimizing
over the first question and solving both subregions recursively therefore
gives the least weighted read count. Ties take the smallest index. There
are at most 3^n regions with n primitive questions, capped at ten.
Calibration adds one to the weight of an assignment per occurrence, with
a starting weight of one for every assignment. All completions remain
binding, including combinations of overlapping histories that cannot occur.

Each compiled tree replays its entire table. A separate scalar oracle
checks all 256 three-input functions under three distributions. The live
study checks each step against the original trace and both exact final
trees against the eager judgment before the monitor receives a reply.

| Search width | Eager reads | Uniform reads | Weighted reads | Weighted reads per forecast | Saved vs eager |
|---|---:|---:|---:|---:|---:|
| 1 | 3,590,675 | 1,579,183 | 1,140,652 | 1.59 | 68.2% |
| 8 | 3,590,675 | 1,872,434 | 1,617,432 | 2.25 | 55.0% |

Each program faced the same 718,135 eligible forecasts in 224 streams.
There were 62,536 paid test checks and 1,976 empty menus. Only the first
eligible forecast in a menu received feedback. No exact execution changed
a release decision. All methods paid the same test checks. These savings
are internal calls to primitive questions, with equal price per call.
They do not measure external observation cost.

## Can an earlier judgment be better?

Both calibration sets of scores favored step three by just two utility
points over step four. Adaptive selection compares each earlier step with
the continuation already chosen for each suffix. A prefix needs at least
eight changed decisions and a strictly positive gain. Pseudocounts have
no vote here. The resulting policy is itself compiled into an exact
decision tree, so an earlier reporting step can take more reads.

| Width | Policy | Correct | Wrong | Held | Utility | Paid utility | Reads |
|---|---|---:|---:|---:|---:|---:|---:|
| 1 | Final | 616,178 | 28,567 | 73,390 | 559,044 | 48,181 | 1,140,652 |
| 1 | Selected | 615,510 | 28,323 | 74,302 | 558,864 | 48,159 | 1,511,962 |
| 1 | Adaptive | 616,641 | 29,315 | 72,179 | 558,011 | 48,108 | 1,577,507 |
| 8 | Final | 615,818 | 28,750 | 73,567 | 558,318 | 48,075 | 1,617,432 |
| 8 | Selected | 613,777 | 28,165 | 76,193 | 557,447 | 47,980 | 1,541,239 |
| 8 | Adaptive | 615,195 | 28,471 | 74,469 | 558,253 | 48,061 | 1,619,758 |

At width one, adaptive changed 4,851 decisions versus final. It earned
463 additional correct releases at the cost of 748 additional errors.
With errors priced at two the net loss was 1,033. Short five-field
shifts alone accounted for 802 points of that loss. At width eight,
adaptive changed 902 decisions. It saved 279 errors while losing 623
correct releases. It gained 192 points during disruptions and lost 257
in ordinary periods. The net loss was 65. Paid utility fell by 73 and 14
respectively. Ordinary periods include recovery.

| Width | Adaptive against | Stream wins / ties / losses | Paid wins / ties / losses |
|---|---|---|---|
| 1 | Final | 42 / 100 / 82 | 44 / 107 / 73 |
| 1 | Selected | 48 / 96 / 80 | 50 / 105 / 69 |
| 8 | Final | 27 / 164 / 33 | 19 / 165 / 40 |
| 8 | Selected | 75 / 131 / 18 | 75 / 132 / 17 |

Four-field disruptions were absent from all fitting. Adaptive utility
relative to final was −76 and −73 on long and short schedules at width
one, +13 and −34 at width eight. Schedules share seeds and menu rows
share histories. These comparisons are descriptive. A gain in one
regime gives little assurance about what happens after it ends.

## Local timing

An additional warm timing run measured complete prediction calls on
long five-field schedules for seeds 1001 through 1009. It checked the
same outputs before timing, rotated the three implementations and
repeated each menu 24 times per implementation. The numbers are medians
of nine per-stream means in nanoseconds, rounded down to whole units.
Setup, fitting, tree compilation and monitor updates are excluded.

| Width | Eager | Uniform | Weighted |
|---|---:|---:|---:|
| 1 | 75 | 66 | 65 |
| 8 | 73 | 67 | 67 |

Uniform execution through `RecursiveInvention::optimize` needed no
calibration checks and reached similar times here. Eligibility, world
prediction, history length and machine load also affect elapsed time.
The small timing differences between tree variants are inconclusive.
These are hot synthetic predictions on one machine. No claim follows
about end-to-end agent speed or open-ended reasoning.

## Reproduce

Run from `agi-model`. Timings vary and are kept out of the replay.

```sh
nice -n 19 ionice -c 3 cargo run --release --locked --offline -j1 --example stopping | diff -u studies/stopping.txt -
nice -n 19 ionice -c 3 cargo run --release --locked --offline -j1 --example stopping -- --timing
nice -n 19 ionice -c 3 cargo test --locked --offline -j1 --all-targets -- --test-threads=1
```
