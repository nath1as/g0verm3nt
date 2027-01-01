# Which requests need another routing question?

Chat Completions, Responses and Anthropic Messages share the price gate
in [cascade.aesp](src/jepa_router/cascade.aesp). This gate applies when
the gateway is already considering a fast model. It can keep standard,
permit fast, or ask the existing tiny local model. The caller still owns
model pinning, loop checks, warm prefixes, endpoint eligibility and retries.

## How the host uses the policy

The [adapter](src/jepa_router/cascade.rs) compiles the bundled source on
first use. Use Aessence revision `ad963ec` or later for register VM option
folds. The host checks 128 combinations of cheap Boolean features against
two possible histories and three size bands in an empty environment.
Invalid actions, questions that read the world and compilation failures
disable speculation for known distinct price pairs. Identical models and
unrecognized prices keep the gateway's previous early return.

The resulting 768 actions are shared across requests. They contain no
prompts, identities, provider replies or learned tenant data. When both
history rows agree, the price gate skips the assistant history scan.
When all three sizes agree on a settled action, it skips size measurement.
Only an open offer asks the tiny model, using the actual token estimate.
The price gate checks history before size. This order prioritizes avoiding
full JSON serialization on Messages and Responses. Chat uses its existing
prompt length. The other protocols count compact JSON bytes without
building another string when they need the estimate.

Features and routing decisions travel together for one immutable request
revision. After a prompt edit, later control passes compute a new snapshot.
In Chat Completions, the calibrated decision now controls standard and fast
selection in both directions. Previously, a refusal could be overwritten by
a second routing pass without calibration. Explicit model pins still require
an opt-in to auto-routing.

## What was measured

The finite tests compare the old price conditions with the source policy
across 3,072 cases including both tiny replies and the 2,000 and 3,000
token thresholds. Each skipped measurement is checked against its possible
alternatives. A separate test checks the mapping from actual host features,
including severity thresholds.

The synthetic replay pairs Messages and Responses with six text lengths,
two history states and two model pairs from the gateway's internal price
table. Both versions agreed on every price decision. These counts cover
only the price gate. Other gateway stages may still inspect the same data.

| Work across 48 cases | Eager | On demand |
|---|---:|---:|
| Assistant history scans | 48 | 24 |
| Request size estimates | 48 | 12 |
| JSON bytes measured | 328,000 | 81,706 |

This replay measures avoidable local work. No paid inference ran. The
calibration correction can change which model runs, so end-to-end price
and quality need separate measurement on successive turns.

From the workspace root, with the sibling Aessence and aeXistence checkouts
available, run the following.

```sh
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway --lib \
  jepa_router::cascade::tests -- --nocapture --test-threads=1
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway -p agd-core \
  --lib -- --test-threads=1
```
