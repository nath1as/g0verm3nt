# Anticipating recovery across turns

The [protocol](turns-protocol.md) was committed at `4824375` before scoring.
The [full replay](turns.txt) reports the same 3,072 episodes per policy,
split by calendar and actual recovery. Each episode has two targets and
eight possible points of correct stake. The totals cover 6,144 decisions
and 24,576 possible points per policy.

| Policy | Correct | Wrong | Open | Direct | Correct stake | Energy | Queries | Wait proposals |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| First available | 2,144 | 2,144 | 1,856 | 0 | 8,416 | 15,360 | 10,240 | 0 |
| Inquiry | 2,168 | 1,976 | 2,000 | 192 | 8,792 | 15,488 | 9,856 | 0 |
| Focus | 2,108 | 1,404 | 2,632 | 704 | 8,876 | 14,880 | 8,976 | 0 |
| Deliberate | 3,840 | 2,304 | 0 | 1,536 | 15,616 | 8,320 | 3,712 | 5,504 |
| Rotated recovery | 3,680 | 2,400 | 64 | 1,280 | 14,816 | 7,488 | 3,648 | 6,528 |

A wait proposal means that a future action was recommended on an idle
tick. The host reconsiders it next tick. The dispatch columns in the
replay count correct, wrong and open forecasts for purchased measurements
before the reply. The unseen columns count the same outcomes at the end
for never measured inputs among 3 through 6. These denominators vary.
Energy is simulated measurement cost. Planner CPU work is excluded.

## What changed

Deliberation beat focus on correct stake in 1,572 episodes, tied in 1,280
and lost in 220. It also made 900 more errors. An open answer and a wrong
answer both earn zero under the protocol, so simply answering more often
can pay. Where neither target could be measured, deliberation answered
every question and got exactly half right.

Changing only the recovery forecast is the cleaner comparison. Correct
recovery won 320 times, tied 2,688 times and lost 64 times. It bought
256 more direct answers and used 832 more energy. All 800 points of net
improvement came from calendars offering both direct measurements.

For example, at recovery one, waiting to measure input 0 at tick 1 leaves
one unit after dispatch. By tick 4 only four units are available, short
of the five needed to measure input 7 while protecting the reserve.
At recovery two both measurements fit. The host supplies the rate.
This experiment tests using that forecast. Learning it remains open.

## Why this cannot demonstrate induction

The experiment enumerates all Boolean tables uniformly. Flip only the
answer of a target that was unmeasured at its deadline. The agent sees
the same history and makes the same forecast through that deadline.
Exactly one member of each such pair makes a definite prediction correct.
Every policy had equal counts of correct and wrong indirect predictions
in each reported group. Deliberation also had 4,736 correct, 4,736 wrong
and 640 open forecasts on the unseen inputs.

After scoring, an independent schedule enumeration checked every possible
dispatch tick, including optional waits. The maximum directly grounded
stake per episode is as follows.

| Direct windows | Recovery 0 | Recovery 1 | Recovery 2 |
|---|---:|---:|---:|
| Neither | 0 | 0 | 0 |
| Only 0 | 0 | 3 | 3 |
| Only 7 | 0 | 5 | 5 |
| Both | 0 | 5 | 8 |

Each cell occurs 256 times. A schedule using only the two targets attains
the full 7,424 points of grounded stake. By the pairing argument, guessing
false on every remaining target yields half the residual stake. This gives
an attainable ceiling of 16,000 correct points, 384 above deliberation.
The ceiling is specific to this exhaustive distribution and scoring rule.
The diagnostic leaves the five original policies unchanged.

To test transfer, use held-out families with shared structure, keep the
uniform tables as a negative control and score errors separately from
abstentions. Compare with direct scheduling under the same resources.

## Replay

From the crate directory with dependencies cached, run

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example turns | diff -u studies/turns.txt -
nice -n 19 ionice -c 3 cargo test --locked --offline -j1 --all-targets -- --test-threads=1
```
