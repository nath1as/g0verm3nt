# Learning when to withhold an inference

The [protocol](trust-protocol.md) was fixed at `3762c0f` after the
[monitor comparison](reliability.md) and before scoring new seeds.
The [full replay](trust.txt) retains each phase and all comparisons.

The world learner makes a prediction. Reflection classifies its risk.
A third Aessence model asks whether releasing a low-risk answer pays
given recent feedback, the state of the world model and the grounds for
trust. It is trained on actual audits. The host supplies eight signals,
the scoring rule, the fallback and the population of related tasks.

## Results

The reflection stage reused the four-field simulation with 12,972
forecast checks. Fitting the reporting policy took 13,453 additional
audits across 48 streams. Histories overlap between conditions. Sixty
contexts reached the eight-check minimum. The fitted model needed seven
of the eight fields to fit these labels at its smallest working ceiling.

Each evaluation condition contains 32 streams. Within a stream all
policies share the same paid measurement, one per nonempty episode.
A correct answer earns one, an error costs two and withholding earns zero.
Each policy commits before the reply.

| Middle block | Audits | Fixed | Pooled | Local | Abstain | Arity veto | Lookup | Learned |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Stable | 9,030 | 106,535 | 106,535 | 106,535 | 0 | 106,535 | 106,535 | 106,535 |
| Up to three fields | 9,015 | 90,737 | 87,934 | 89,011 | 0 | 80,071 | 89,496 | 89,496 |
| Unrestricted | 8,733 | 57,450 | 66,521 | 62,604 | 0 | 64,400 | 67,831 | 67,831 |

On unrestricted streams the learned policy beat pooled trust on 30
streams and lost on two. The benefit came from recovery. During the
unrestricted phase it lost 1,288 points against pooled trust and made
2,453 errors compared with 1,224. In the return phase it recovered
2,598 more correct answers. For users with a higher error penalty the
choice may reverse.

On the milder shift the learned policy beat pooled trust on 26 streams,
tied on three and lost on three. Keeping every low-risk answer still
earned 1,241 more points overall. All policies that attempted forecasts
agreed on stable streams.

## What was learned?

**Exact lookup made the same release decision on every one of the
310,657 scored forecasts.** There were 308,397 forecasts in contexts
with training labels. On another 2,079 the learned answer was open and
both policies used pooled trust. The 181 remaining inferences agreed
with that fallback. The policy benefited from remembering context.
The experiment found no incremental gain from generalization.

The reported error counts concern the low-risk candidates only. Many
episodes share the same generator and prefix patterns. The monitor
observes only the first available candidate in each episode. Changes
to that selection policy, to the cost of mistakes or to the mix of
environments require new evaluation. A more discriminating test would
withhold entire contexts during fitting and measure how often a new
inference actually changes a decision.

## Replay

From the crate directory with dependencies cached, run

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example reliability | diff -u studies/reliability.txt -
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example trust | diff -u studies/trust.txt -
nice -n 19 ionice -c 3 cargo test --locked --offline -j1 --all-targets -- --test-threads=1
```

## Exploratory check with entire contexts removed

After the original comparison tied lookup, a [second replay](trust-holdout.txt)
used fresh seeds 301 through 332. For each of the 86 contexts represented
in training, refit on the original audits excluding **every** audit with
that context. Select the corresponding fit for each scored forecast.
For contexts already absent, use the full fit. The harness asserts that
the active fit never has a direct label for a scored context. These
overlapping fits are a diagnostic with a different model per context.

The learned policy inferred a judgment on 273,907 forecasts and left
34,739 open. Every inferred decision agreed with pooled trust. Open
judgments used pooled trust by design. Across all three conditions
there were **zero changed decisions**. Even with memorization of the
tested context excluded, the inferred answers provided no extra decision
value here. This result is limited to the specified signals, learner,
costs and task distribution.

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example trust -- --holdout | diff -u studies/trust-holdout.txt -
```
