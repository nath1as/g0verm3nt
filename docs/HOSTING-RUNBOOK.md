# Hosting runbook: one mind in a scale-to-zero container with an R2 home

**Draft. Not run.** Nothing in this file has been executed against Cloudflare Containers or a real R2 bucket. The daemon's homed mode is tested over an in-memory home only; the S3 driver is tested in aeXistence against an in-process S3 server. Treat every step as a plan to check.

## What runs

One `agathodaemond` process per tenant, in a container that is started on connect and slept when idle. Its disk is thrown away at sleep. Its store lives in an R2 bucket under a prefix of its own (`tenant-<id>/`); the container's disk holds only a cache and small rebuilt files.

## Environment

| Variable | Meaning |
|---|---|
| `AGD_S3_ACCESS_KEY_ID`, `AGD_S3_SECRET_ACCESS_KEY` | R2 API token scoped to this bucket (names are configurable in `[store]`). Never in `config.toml`, never logged. |
| `AGD_S3_SESSION_TOKEN` | Only for temporary credentials. |
| `AGD_VAULT_KEY` | 32 random bytes, base64. **Required** in homed mode. Keep it with the tenant's secrets, not in the bucket: provider keys are in the bucket only encrypted with it. Losing it loses the stored provider keys. |
| `AGD_MODEL`, provider key variables | As for any daemon. |

`config.toml` in the image (no secrets):

```toml
effector = "client"
[store]
home = "s3"
endpoint = "https://<account>.r2.cloudflarestorage.com"
bucket = "minds"
prefix = "tenant-<id>/"
region = "auto"
cache_dir = "/var/cache/agd"
cache_budget_bytes = 536870912
# durability: default { batch = { changes = 16, millis = 1000 } }
```

`cache_dir` should be on the container's local disk; the daemon needs `--store <state dir>` (default under `$XDG_DATA_HOME`) for the files it rebuilds at start (`vault.json`, `model.json`, `pricing.json`, `mcp_pins.json`, `eval/latest.json`, the JSONL mirror).

## Wake

1. The container starts and runs `agathodaemond`.
2. The daemon reads `[store]`, reads the three credential variables, and refuses to start without `AGD_VAULT_KEY`.
3. It opens the bucket's head and commits it again with its own nonce (the takeover). Any other instance of this tenant that was still running is fenced at its next commit.
4. The state files are laid down from the state History before anything reads them: the vault is opened and checked with the key, the chosen model is restored, MCP pins and prices come back.
5. The cache starts empty (a cache is never trusted across opens). A History is fetched when first used; sealed parts are read by range. The library reports about 7 requests and 30 KB for a cold open of a large History (not measured here).

## While awake

- Every change goes to the cache and is committed to the bucket as the durability setting says. Default `batch { changes = 16, millis = 1000 }`: an abrupt kill loses at most 16 changes of a History, and with the daemon's own timer (it drives the library's `commit_due` every 250 ms) none older than about a second plus one commit.
- The daemon says a turn finished, that it is idle, that a key or model was accepted, or that it is shutting down, only after a head naming everything so far is in the bucket. A failed save shows an attention event ("Not saved: ...") and the daemon does not report idle until a later attempt works (retried every 5 s, and before idle).
- Cost: roughly 2 PUTs per commit (a tail object and the head), 0 GETs for a warm cache. Costs of a seal or repack are in `aeXistence/docs/home.md`, "Requests".

## Sleep

Before the platform sleeps the container the daemon should be told to stop (`agd shutdown`, or SIGINT). It then settles the state files, commits, and returns only when the head is in the bucket; a failure is printed and the exit status is 1. The daemon also saves before it reports idle and before its own Sleep hooks run, so a platform that kills the container without a signal after "idle" loses nothing acknowledged. A kill mid-turn loses at most what the durability setting allows.

## A fenced instance

If another instance opened the same prefix, this one learns at its next commit. It then: tells attached clients once, "this mind was opened elsewhere; this instance is stopping"; refuses new work; writes nothing more to the bucket (the library refuses every write; the only objects it may have put are those of the commit that failed, which no head names and the next open deletes); shuts down; and exits with status **75**. A supervisor must not restart it blindly: a restart takes the home back and fences the other instance in turn.

## Export a tenant

Stop the tenant's daemon first (opening the store takes it).

```sh
agd store usage --json --config config.toml           # bytes per kind, logical and stored
agd store export tenant-<id>.agdarchive --config config.toml
```

The archive extracts to a local store with aeXistence's `copy::extract_archive`; opened locally it gives the same ids and digests. Provider keys inside are encrypted with the tenant's `AGD_VAULT_KEY`.

## Move a local mind into a bucket

```sh
AGD_VAULT_KEY=... agathodaemond          # once, locally: seals vault.json
agd store import-state --from ~/.local/share/agathodaemon/store --config config.toml
```

This carries the state files only (vault, chosen model, prices, MCP pins, eval summary). It does not copy the Histories (history, telemetry, record); there is no importer for those yet.

## Delete a tenant

Not exposed by `agd`. The library has `delete_store(&home, force)` (commits an empty head, deletes every object under the prefix, lists again; refused while the head says a writer holds the home unless forced, which fences that writer). Until it is wired, delete by prefix with the provider's tooling after the daemon is stopped, and delete the tenant's `AGD_VAULT_KEY` from the secret store.

## Not covered

- Real-bucket behaviour (run the opt-in test first: see the README, "Store home").
- The permission engine's files (`permissions.toml`, `secrets.toml`, audit log, undo journal) of a local-effector daemon stay on the container's disk; a hosted mind uses the client effector, which has none.
- Several instances of one tenant at once: not possible by design (one writer per prefix).
