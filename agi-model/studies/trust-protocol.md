# Can the agent learn when to withhold a low-risk forecast?

A follow-up to the [monitor study](reliability.md). Freeze before scoring
fresh seeds. Keep its stream generator, four-field reflection training,
menus, one first-in-menu audit per nonempty episode and scoring. Use all
three conditions. Training uses seeds 101 through 116. Evaluation uses
201 through 232. No outcome from evaluation enters fitting. Start with
an empty monitor per stream. The per-stream history updates online from
chosen replies even when a policy withholds its answer.

For each eligible forecast record these eight bits, in order, before
the reply.

* At least two, at least four, at least six errors among the last 16
  pooled checks, as three separate bits.
* At least two errors among the last four pooled checks.
* All sufficient reasons suspended by the local monitor.
* The world model currently requires more than two fields.
* The prediction survives allowing one more field.
* The predicted answer disagrees with a strict majority of observations.

Form training labels only for contexts with at least eight actual audits.
Withhold if errors times three reach the number checked. This corresponds
to nonpositive empirical utility at +1 / -2 / 0. Fit a new Aessence model
starting at one field, using only these labels. Fall back to the pooled
monitor on an open answer. Compare against fixed trust, pooled and local
monitoring, always abstaining, withholding when world arity exceeds two,
and an exact lookup of eligible training labels with the same pooled
fallback. Keep feature design, thresholds and score fixed after scoring.

Report correct, wrong, withheld, utility and paired stream comparisons to
pooled and lookup. Split by condition and phase. Separate labeled, inferred
and open contexts, counting changes and utility changes versus lookup.
Charge training checks, including repeated histories across conditions.
This tests new samples of the same generator, not independent domains.
