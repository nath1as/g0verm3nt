# Does a learned judgment help as a question in the next search?

Freeze before scoring. Keep the [invention study](invention-protocol.md)
candidate order, signed utility, first-in-menu feedback, all-cell support
minimum of eight checks and low-risk menus. Reuse its training streams
(101 through 116). For validation use 601 through 608 under the same
stable, three-field and unrestricted long schedules. Use only the one
paid check per nonempty episode for both fitting and validation.

## Composition

Start with the same 278 primitive questions. In layer one fit the best
table per single question and per pair, plus the best constant. Rank
by training utility, fewer arguments, ascending argument indices and
smaller table. Withhold on strictly negative release utility. Keep the
first eight different training output vectors. Append these concepts
in order as new questions. In each subsequent layer try all pairs with
at least one argument from the most recent layer. The other can be a
primitive or any concept already appended. Require a new output vector
among learned concepts. Retain all earlier candidates for selection.
Stop after four layers or a partially filled layer. Equal outputs on
training rows only suppress candidates, never imply equivalence elsewhere.

Select the concept with greatest validation utility, preferring earlier
candidates on ties. Freeze it before evaluation. Compare with

* fixed release and pooled monitoring
* the original single-layer winner from training alone
* a fresh single-layer search using the union of training and validation
* selection from 32 single-layer concepts on the same validation checks
* recursion keeping only the best new concept per layer for four layers

The union fit and both validation searches have equal feedback budgets.
Search time and expressive capacity can differ. The 32-candidate flat
control matches the maximum number of candidates offered to validation.
Show accepted candidates per layer, the selected dependencies, fitting
and validation scores where applicable, and whether selection reused
an earlier judgment.

## Test

Use fresh seeds 701 through 732 on the original long schedule and
801 through 832 on three short shifts. Include stable streams once,
and both schedules at three, four and five fields. Four-field episodes
use the same shuffled projection generator with four selected fields.
There is no four-field schedule in training or validation. Inputs still
have five bits and the function may ignore some selected fields.

Report checks, empty menus, correct, wrong, withheld, utility, and
disagreements of the eight-wide recursive selection with each control.
Separate ordinary and shifted periods and paired stream wins, ties and
losses. Include the difference on the paid row alone. Compare the packed
search with independent scalar enumeration on small fixtures. Recheck
archived results of the existing learner.
