# Xenosynthesis Watch

Run one decision check from CI, cron or an agent scheduler. The Rust client
prints JSON on the initial check and when an answer changes. An unresolved
answer is `null`. A successful unchanged check has empty stdout. A failed
check exits nonzero and leaves the previous baseline in place.

## Release readiness

Build from the repository root on Linux. Use a gateway that supports
[`POST /v1/decisions`](../../../crates/agd-gateway/DECISIONS.md).
Set `XENOSYNTHESIS_API_KEY` in the environment. The default origin is
`https://api.xenosynthesis.com`. Override `XENOSYNTHESIS_ORIGIN` for a
test gateway, for example `http://127.0.0.1:8090`. Use the gateway's
configured default model in your request.

```sh
cargo build --locked --manifest-path golem/Cargo.toml -p xeno-watch
golem/target/debug/xeno-watch release.json --state "$HOME/.local/state/release-watch" --report
```

Have a trusted producer refresh `release.json` atomically before each check.
Use unique field names and a separate state directory per watch.

```json
{
  "scope": "ci-policy-v1",
  "subject": "storefront-main",
  "model": "qwen4-35b-a3b",
  "inputs": {
    "green": false,
    "approved": {
      "source": "review",
      "revision": "17",
      "criterion": "The release owner approved deployment",
      "text": "Still reviewing."
    }
  },
  "goals": {"release": "green ? approved : Bool(false)"},
  "allow_provider": ["approved"]
}
```

The first check reports a blocked release because `green` is false.
Changing only the review text or revision triggers no request while this
ground holds. When CI turns green, the client asks the gateway again.
With provider calls disabled and no cached review, the next event is

```json
{"changes":{"release":{"previous":{"value":false,"because":{"green":false}},"current":null}}}
```

If your review system supplies an authoritative Boolean, put it directly
in `approved`. Treat classification as advice. Watch cannot approve,
deploy, or message anyone by itself.

## Data and authority

- On a gateway check the complete request goes to Xenosynthesis. The client
  strips `allow_provider` unless started with `--execute`. Both this flag
  and a sufficient file allowlist are required for an upstream classifier
  call. Keep the file and all policy fields under operator control.
- Set an optional random `XENOSYNTHESIS_SESSION_KEY` of at least 16 bytes
  for five-minute gateway reuse. Keep a distinct secret per authority.
  Local replay requires a sufficient set of current Boolean inputs for
  **every** goal. A previous model reading cannot satisfy this check.
  An unknown goal always requires a fresh gateway check.
- State contains a keyed policy identifier, goal and slot names, verdicts
  and one sufficient set of Boolean values per settled goal. Protect the
  directory as sensitive, trusted data. It persists across process restarts.
  Change the scope when the meaning or trust of a fact changes. Changing
  the policy, credentials, origin or subject starts a fresh baseline.
  The input producer owns freshness. Watch cannot detect a stalled feed.
- `--report` emits successful check statistics to stderr, including provider
  usage when available. Check `totals_reported` and `cache_reported`
  before estimating spend. Failed checks can also incur upstream costs.
  Delivery is the scheduler's responsibility. The local checkpoint follows
  a successful stdout write and does not acknowledge remote delivery.

## Hermes integration

Hermes supports [script-only jobs](https://hermesagent.com/docs/guides/cron-script-only).
Use a private Bash wrapper under `~/.hermes/scripts/release-watch.sh`.
Adjust the paths, arrange for fresh inputs, and supply credentials to the
scheduler process. Keep secrets out of the wrapper and its output.

```bash
#!/usr/bin/env bash
set -eu
exec "$HOME/.local/bin/xeno-watch" "$HOME/.config/xenosynthesis/release.json" \
  --state "$HOME/.local/state/release-watch"
```

Install the binary at the path above and test the wrapper manually.
If you want delivery to a configured Telegram channel, the operator can
create a job with the following command. Review the destination first.

```sh
hermes cron create "every 5m" --no-agent --script release-watch.sh --deliver telegram --name release-watch
```

The Hermes scheduler skips its model on this path. A separately authorized
Xenosynthesis classifier may still run. The same binary can run directly
from an existing CI job. The integration test exercises the binary and
the gateway on loopback without installing Hermes or contacting a provider.

```sh
cargo build --locked -p agd-gateway --bin agd-gateway
AGD_GATEWAY_BIN="$PWD/target/debug/agd-gateway" cargo test --locked --manifest-path golem/Cargo.toml -p xeno-watch -- --include-ignored
```
