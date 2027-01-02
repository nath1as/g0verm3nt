# Can a learner recognize its own mistaken inferences?

Freeze before scoring. A fresh world model starts at one field. An
independent model learns a question about this learner from actual checks
of its forecasts. Neither candidate inputs nor hypothetical labels enter
the second model as evidence. Freeze that model for evaluation.

## Representation and rule

Record only definite, unobserved forecasts. Before feedback encode these
six tests as bits from least to most significant.

* The current ceiling exceeds one field.
* A one-bit neighbor was observed with the forecast answer.
* A one-bit neighbor was observed with the opposite answer.
* Fewer observations agree with the forecast than disagree.
* The closest disagreeing ceiling is more than one field above the current one.
* At least a quarter of votes at that closest ceiling oppose the forecast.

Pool checks by signature. After four or more checks label the signature
risky if at least a quarter of the forecasts failed, otherwise low risk.
Rebuild an Aessence model starting at one field on these labels. A risk
assessment can rank a check. It cannot change a world answer.

## Tasks

Enumerate every distinct truth table depending on at most two fields.
Use eight shared permutations of the input rows per width, Fisher-Yates
with SplitMix64 from zero, continuous across permutations within each
width, drawing indices modulo the remaining length.

Train on four fields, prefix lengths 4, 6 and 8. For each prefix check
every definite unobserved prediction against the host from a fresh copy
of that prefix. Count each check and each prefix row. Prefixes and checks
overlap. These counts describe workload, not independent samples.

Evaluate on five fields, prefix lengths 5, 8 and 11. The menu is the
first 16 definite unobserved predictions in the remaining permutation,
or all such predictions when fewer. Report empty and singleton menus.
Each policy gets one check per nonempty menu with equal price, duration
and stake. Rank before accessing any further labels.

* First in menu order.
* Aessence inquiry on this menu, including its input order tie break.
* Highest raw smoothed error rate (errors + 1) / (checks + 2).
* Highest learned risk, with unknown between high and low.
* Reverse that learned ordering as a control.

Use menu order on ties except for inquiry. Count how often the check
finds an error. Compare correct, wrong and open answers across the
original menu after incorporating the single reply. Report paired wins,
ties and losses for finding mistakes and for final correct counts.
Separate risk on directly labeled signatures from inferred and open
ones. Report results by prefix as well as overall.

As a negative control repeat evaluation on 112 pseudorandom unrestricted
five-field tables using the low 32 bits of successive SplitMix64 draws
from seed 12345 and the same permutations. Do not select settings by
these results. The structured split tests transfer to a larger width
within a related family. It cannot establish general self-improvement.
