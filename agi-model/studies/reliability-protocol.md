# Does a reason for trusting a forecast survive a change of task?

Freeze before scoring. Train the four-field reflection model exactly as
in the [previous study](reflection-protocol.md). Freeze it. No learner
sees stream boundaries, seeds, task families or unrevealed answers.

## Monitoring

Audit definite, unobserved, low-risk forecasts. For each, the reflection
model supplies all minimum masks sufficient for low risk, including
alternatives. A reason is a mask together with the selected bit values.
Maintain a history for each reason and a pooled history. A resolved
check counts once in the pool and once per applicable reason.

Keep the last 16 checks in each history. Start trusting. With at least
eight retained checks, suspend when at least a quarter failed. Recompute
after every reply. A local judgment stands while at least one of its
sufficient reasons is trusted. These thresholds and the use of
alternative reasons are design choices. No task labels tune them.

## Streams

Use 16 SplitMix64 seeds 1 through 16. Each stream has 288 five-field
episodes in three consecutive blocks of 96. Each episode starts a fresh
world model at one field. Shuffle five field positions, draw one 64-bit
function and shuffle the 32 inputs, in that order. Use descending
Fisher-Yates with draws modulo the remaining length. Project each input
onto the first k shuffled fields, packing the first as bit zero. The
corresponding bit in the function is its answer. Use k=2 throughout
the stable control. In the middle block only, also test k=3 and k=5
on separate matched streams. Prefix lengths cycle through 5, 8 and 11.
Keep only the first 16 remaining low-risk forecasts in permutation order.
Count empty menus. Each nonempty menu costs one check.

## Policies and outcomes

Before the reply, score the whole menu under fixed trust, pooled trust,
and local trust using identical first-in-menu checks. Compare with
local trust choosing its own check, prioritizing any suspended reason
then breaking ties by menu order. All policies start fresh per stream
and carry their histories across both changes. Only the chosen reply
enters that policy's history. A fifth control always abstains.

Report correct, wrong and withheld predictions. Score one per correct,
minus two per wrong and zero per abstention. Report paired stream wins,
ties and losses against fixed trust. Split by phase, include all three
streams and charge all audits. Track first suspension in the middle
block and first subsequent return to no suspensions in the final block
in episode offsets starting at zero. Report missing events and stable
false alarms. Reinstatement can be temporary. This tests a hand-defined
monitor on synthetic streams, with no claim of general change detection.
