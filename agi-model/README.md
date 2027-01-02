# Aessence model for xenosynthesis

This Rust crate runs a small, revisable Boolean model and selects observations
under a budget. Aessence supplies the language, concept representation and
recursive rule learner. This crate owns the decision about what to inspect
when several predictions matter. It has no provider, storage or action
executor. It is an independent Cargo workspace inside xenosynthesis.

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

## Limits

Inputs are bit masks over one to ten host-defined fields. One model
represents one stable question. The host must provide a consistent field
order and scope. No personal data or live measurements are needed to run
the example. The replay test checks candidate scores and both branches
against independently rebuilding models for all 6,561 partial three-bit
histories. This tests implementation consistency. Real decision quality,
goal discovery and long-horizon resource management remain open.
