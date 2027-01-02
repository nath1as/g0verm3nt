# When is it worth asking what matters?

A learner with one turn left can use it to settle a fact or to ask which
facts deserve attention. In the [travel credit example](prefix.json) the
learner has already heard two negative replies. It spends its last turn
clarifying a priority that will guide three more inquiries. Change the
second reply to yes and it asks about input 3 instead. The odds on the
two priorities stayed equal. What changed was the opportunity cost of
asking about them.

This extends the [attention study](../attention/README.md). An answer
about importance can guide an inquiry even when it rules out **zero**
possible explanations of the observations.

## One task

The [first protocol](protocol.md) gives the learner two possible
priorities. One of them is the intended goal. Asking which one costs the
same as an observation. A goal is settled only when every remaining
rule gives the same answer on its input. The objective is to minimize
unsettled weight, then calls. Stopping early is allowed.

Each entry is the percentage of intended goals settled. Commit pursues
the first goal. Never optimizes over the supplied odds without asking.
First pays to check immediately. Adaptive can ask at any point or skip
the check. Free receives the correct priority before the first turn.

| Odds | Turns | Commit | Never | First | Adaptive | Free |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1:1 | 3 | 24.40 | 28.72 | 0.00 | 28.72 | 47.47 |
| 1:1 | 4 | 46.35 | 62.50 | 47.47 | 62.50 | 77.08 |
| 1:1 | 5 | 60.57 | 89.14 | 77.08 | 89.14 | 96.73 |
| 3:1 | 3 | 35.94 | 36.01 | 0.00 | 36.01 | 47.47 |
| 3:1 | 4 | 61.72 | 67.26 | 47.47 | 67.26 | 77.08 |
| 3:1 | 5 | 78.65 | 92.22 | 77.08 | 92.22 | 96.73 |

Adaptive never improved settlement over Never. At equal odds with five
turns it made 124 checks, all deferred, and saved 36 calls overall
(13,048 versus 13,084 for the same 2,396 settlements in 2,688 cases).
There were no checks in the other five adaptive runs. With three turns,
checking first leaves too little time to settle either goal in these
families. That policy stops after the check.

## Several tasks sharing an interest

The [second protocol](reuse-protocol.md) keeps the priority stable across
independent tasks. Every task has three turns and a fresh rule. A single
paid answer about importance applies to the remaining tasks. The planner
works backwards, including the cost of the remaining tasks when it prices
stopping, asking for an observation or confirming the priority.

Fixed chooses the better of Never and First separately for each parent
and goal pair before observing any answers. The last column gives mean
calls per task, including checks. Never uses all three calls per task.

| Odds | Tasks | Never % | First % | Fixed % | Adaptive % | Adaptive calls |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1:1 | 2 | 28.72 | 23.74 | 28.72 | 30.03 | 3.000 |
| 1:1 | 4 | 28.72 | 35.60 | 35.75 | 36.61 | 2.833 |
| 3:1 | 2 | 36.01 | 23.74 | 36.01 | 36.01 | 3.000 |
| 3:1 | 4 | 36.01 | 35.60 | 36.49 | 38.02 | 3.000 |

At equal odds over four tasks, most of the gain comes from being able to
reuse a confirmed interest. Choosing when to ask adds 0.86 percentage
points over Fixed and costs more calls than Fixed (2.833 versus 2.542).
With two tasks at 3:1 the timing option provided no benefit.

**Scope matters.** In a separate stress test we reversed the priority
after task one. Checking first and blindly reusing the stale answer
settled 0.67% over two tasks and 1.00% over four, including task one.
Giving the two goals equal weight each task settled 28.72% in all these
runs except four tasks at 3:1, where it settled 29.35%. These are two
controls under a deliberate scope violation. We did not grade the
adaptive policy under drift.

## Replay and interface

Run from the agi-model directory. No model server is needed.

```sh
nice -n 19 ionice -c 3 cargo test --release --locked --offline -j1 --bin talk attention:: -- --test-threads=1
nice -n 19 ionice -c 3 cargo build --release --locked --offline -j1 --bin talk
for file in once twice recurring prefix confirmed; do
  target/release/talk --focus-teaching "studies/priority-review/$file.json"
done
```

* The [single](once.json), [two](twice.json) and [four](recurring.json)
  task examples open with inputs 0, 5 and 0 respectively. The host supplies
  two weight vectors in input order 1, 2, 7, 8, 13, 14. The first is
  `focus.weights`. The second is `focus.review.alternative`. Supply two
  positive integer masses in `odds` and the number of additional independent
  tasks in `future_tasks` (default zero). Oversized plans that could overflow
  the exact score range are refused.
* `next` gives an ordinary input, `"review"` or null for stopping.
  `check` prices reviewing immediately. `best` includes the option to
  defer. Costs sum over the weighted sequences represented by `population`.
  `stop` ends only the current task. On a tie the planner prefers stopping,
  then the earliest ordinary input in menu order, then review.
* At [prefix](prefix.json), record the priority reply as
  `focus.review.confirmed` with value `"current"` or `"alternative"`.
  Keep ordinary `answers` intact. The [confirmed example](confirmed.json)
  exhausts the budget and preserves all 43 compatible rules.
* At a task boundary the host can use `next_task_focus` with empty
  `answers`, the same family and a fresh budget. An open review carries
  a shorter horizon. A confirmed one becomes plain weights. The host must
  track expiry and discard these weights when the shared interest ends.

The [archive](results.ndjson) counts weighted cases exactly over two
112-rule families and six cyclic goal pairs per family. Each score is
[settled goals, calls]. For one task the order is Commit, Never, First,
Fixed, Adaptive, Free. For repeated tasks it is Never, First, Fixed,
Adaptive, stale reuse, equal weights under reversal. Archive population
counts tasks across all weighted sequences. The large totals come from
multiplication over independent draws. Tests replay every row and check
the planner against explicit small worlds and pairs of worlds.

These synthetic results assume truthful replies, supplied candidate
interests, known odds and a declared duration. The planner cannot infer a
new interest or notice a silent change of priorities from facts that are
independent of them. The experiment concerns symbolic teaching advice.
It does not train a conversational model.
