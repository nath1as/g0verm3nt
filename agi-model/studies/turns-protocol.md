# Does an agent benefit from anticipating its own recovery?

Freeze before scoring. A single binary question has three input bits.
Enumerate all 256 truth tables. A learner with a starting ceiling of one
field receives the answers at 1 and 2. It must predict input 0 by tick 3
(stake 3) and input 7 by tick 6 (stake 5). Include four calendars and
recovery rates 0, 1 and 2, for 3,072 episodes per policy. These are
related tasks. Each policy starts from scratch on each episode.

Initial energy is 4, capacity 6, protected reserve 1. Charge the full price
on dispatch. Recover at the actual rate on every elapsed tick, including
while busy. Only one measurement can be pending. Host replies arrive
after the advertised duration. Close a goal after processing any reply
at its deadline. Record the actual forecast at closure. Never use a
future correction to improve this score.

| Input | Start ticks inclusive | Price | Duration |
|---:|---|---:|---:|
| 3 | 0 to 2 | 1 | 1 |
| 4 | 0 to 1 | 2 | 2 |
| 5 | 1 to 4 | 2 | 1 |
| 6 | 3 to 5 | 1 | 1 |
| 0 | 1 only | 4 | 2 |
| 7 | 3 to 4 | 4 | 2 |

The four calendars include neither, either or both direct measurements
of 0 and 7. Use the displayed order. A measurement is eligible if its
reply can arrive by at least one outstanding deadline. Never query
already observed inputs. Every tick reconsider the menu if idle.

Compare the first eligible offer, ordinary Aessence inquiry, one-step
goal focus, and two-step deliberation. Focus counts only goals reachable
by that offer in time. Deliberation may wait or stop. It compares
the worst branch across both replies, allowing a different second check
after each reply. Score twice the stake for a directly observed target,
once for a conditional answer, zero for an open one. Prefer lower total
worst-case cost on equal guaranteed score. Replan on real feedback.
Include an ablation rotating the predicted recovery rate 0→1→2→0, leaving
physical recovery and actual dispatch checks unchanged.

Report correct, wrong and open predictions separately, total stake of
correct answers, directly grounded answers, costs, queries, and proposals
to wait. Compare deliberation against focus and rotated recovery per
episode on correct stake, preserving ties and losses. Report results by
calendar as well as overall. Include a second score on the four inputs
other than the two given rows and two targets, restricted to those never
measured. These sets can differ across policies. Do not tune on results.
