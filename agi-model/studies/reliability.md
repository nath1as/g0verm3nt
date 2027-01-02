# Rechecking the grounds of trust

[Protocol](reliability-protocol.md) fixed at `2aeb714`. The [replay](reliability.txt)
has the full counts, paired outcomes, first suspension and recovery times.
The agent sees a new world each episode. It carries a history of checks
on its own low-risk predictions. Each judgment is scored before feedback.
A correction can affect only subsequent episodes.

## Utility over all three phases

Each correct prediction earns one, an error costs two and withholding
earns zero. Each policy is charged the same one audit per nonempty menu.
The score excludes audit cost. The previous reflection model is frozen.

| Middle block | Audits | Fixed trust | Pooled | Local reasons | Local with retest | Always abstain |
|---|---:|---:|---:|---:|---:|---:|
| Stable | 4,526 | 52,777 | 52,777 | 52,777 | 52,777 | 0 |
| Up to three fields | 4,512 | 45,111 | 43,953 | 44,310 | 44,332 | 0 |
| Unrestricted | 4,375 | 27,991 | 32,950 | 30,972 | 31,040 | 0 |

All 16 stable streams finished without a suspension. The two-field
structure guarantees the observed agreement under this generator.

On unrestricted worlds the pooled monitor suspended in all 16 streams.
It cut errors from 7,233 to 683 across the three phases while withholding
14,691 forecasts. It also withheld 1,675 correct forecasts after the
original conditions returned. Its first clear reading in the return
phase came at offsets 5 through 12. Local reasons cleared at offsets
17 through 36. A reason checked infrequently can stay suspended long
after conditions change. Prioritizing suspended reasons changed just
six checks across the entire unrestricted experiment.

On the milder shift pooled monitoring lost to fixed trust on 12 streams
and tied on four. Each avoided error saved two points but the monitor
also withheld 1,754 correct forecasts to avoid 298 errors. Local
monitoring reduced the loss. Neither approach established a general
advantage. The cost of being wrong and the frequency of mistakes matter.

These are simulations. The 16-check history, eight-check minimum and
one-quarter threshold were supplied. This experiment measures the
consequences of those choices. It does not show that the agent learned
a suitable threshold or inferred a change in the world's causal laws.
