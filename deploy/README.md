# agd-gateway Single-Node Staging Deployment Runbook

This directory provides a self-contained single-node staging deployment kit for `agd-gateway` and per-tenant `agathodaemond` daemons.

## Bundle Contents

- `Containerfile` — Multi-stage Rust (`rust:1.88-slim`) -> `debian:bookworm-slim` image containing `agd-gateway`, `agd`, `agathodaemond`, `bubblewrap`, `ca-certificates`, and `curl` running as non-root `agd`.
- `systemd/agd-gateway.service` — Hardened systemd unit for `agd-gateway`.
- `systemd/agathodaemond@.socket` & `systemd/agathodaemond@.service` — Socket-activated hibernating per-tenant daemon template units (`/run/agd/%i.sock`).
- `cloudflared.yml.example` — Outbound-only Cloudflare Tunnel configuration (`api.example.com` -> `http://127.0.0.1:8090`, catch-all `http_status:404`).
- `gateway.env.example` — Environment template (placeholders only).
- `smoke_staging.sh` — Staging ZDR + proxy + read-only shared-pool smoke script.

---

## 1. Container Deployment

Because `xenosynthesis/Cargo.toml` uses sibling path dependencies (`../aeXistence/aex`, `../aeXistence/aex-home-s3`, `../aessence/crates/aessence`), build from the parent directory containing `xenosynthesis/`, `aeXistence/`, and `aessence/`:

```bash
cd /path/to/workspace-root
docker build -f xenosynthesis/deploy/Containerfile -t agd-gateway:staging .
```

Run with host directories mounted for durable Continuum state and per-tenant UDS sockets:

```bash
docker run -d \
  --name agd-gateway-staging \
  --restart unless-stopped \
  --env-file /etc/agd/gateway.env \
  -p 127.0.0.1:8090:8090 \
  -v /var/lib/agd:/var/lib/agd \
  -v /etc/agd/api-keys.txt:/etc/agd/api-keys.txt:ro \
  -v /run/agd:/run/agd \
  agd-gateway:staging \
  --listen 0.0.0.0:8090 \
  --data-dir /var/lib/agd \
  --uds-dir /run/agd \
  --shared-pool-dir /var/lib/agd/shared \
  --api-keys-file /etc/agd/api-keys.txt \
  --upstream-api-key-env AGD_UPSTREAM_API_KEY \
  --upstream-model "${AGD_UPSTREAM_MODEL:-qwen4-35b-a3b}"
```

### `agd-gateway` CLI Flag Reference

All supported flags on `agd-gateway`:

| Flag | Purpose |
| --- | --- |
| `--listen <ADDR>` | Bind address (default `127.0.0.1:8090`) |
| `--data-dir <DIR>` | Tenant state root (default `./data`) |
| `--uds-dir <DIR>` | Per-tenant daemon socket directory (default `/run/agd`) |
| `--ed25519-pub-b64 <B64>` | Base64-encoded 32-byte Ed25519 public key for JWT verification |
| `--kid <ID>` | Key ID registered for `--ed25519-pub-b64` (default `default`) |
| `--api-keys-file <PATH>` | `<tenant_id>:<key>` bearer key file (`#` comments supported) |
| `--conceptd-url <URL>` | Optional `aessence_conceptd` base URL |
| `--allow-loopback-conceptd` | Permit loopback `conceptd` URL (local/staging only) |
| `--github-webhook-secret <SECRET>` | HMAC secret for `POST /v1/webhooks/github` |
| `--shared-pool-dir <DIR>` | Read-only shared pool backing `/v1/shared/<slug>/<key>` |
| `--upstream-openai-url <URL>` | Upstream OpenAI-compatible `/v1/chat/completions` URL |
| `--upstream-api-key-env <ENV_NAME>` | Name of environment variable holding upstream bearer key |
| `--upstream-model <MODEL>` | Default upstream model identifier (default `qwen4-35b-a3b`) |
| `--allow-loopback-upstream` | Permit loopback upstream inference URL (local/staging only) |

---

## 2. Systemd Deployment

### 2.1 Install binaries, user, and configuration

```bash
cargo build --release --locked -p agd-gateway -p agd-cli
sudo install -m 0755 target/release/agd-gateway /usr/local/bin/agd-gateway
sudo install -m 0755 target/release/agd /usr/local/bin/agd
sudo install -m 0755 target/release/agathodaemond /usr/local/bin/agathodaemond

sudo groupadd --system agd
sudo useradd --system --gid agd --home-dir /var/lib/agd --shell /usr/sbin/nologin agd
sudo install -d -o agd -g agd -m 0750 /var/lib/agd /var/lib/agd/shared /var/lib/agd/tenants /run/agd
sudo install -d -o root -g agd -m 0750 /etc/agd

sudo cp deploy/gateway.env.example /etc/agd/gateway.env
sudo chown root:agd /etc/agd/gateway.env
sudo chmod 0640 /etc/agd/gateway.env
```

Create `/etc/agd/api-keys.txt` (`chmod 0640`, `root:agd`) with one `<tenant_id>:<key>` entry per line:

```text
# tenant_id:bearer_secret
staging-smoke:REPLACE_WITH_RANDOM_BEARER_KEY
```

### 2.2 Install and enable units

```bash
sudo cp deploy/systemd/agd-gateway.service /etc/systemd/system/
sudo cp deploy/systemd/agathodaemond@.socket /etc/systemd/system/
sudo cp deploy/systemd/agathodaemond@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now agd-gateway.service
```

Enable a hibernating per-tenant daemon socket unit (example tenant `staging-smoke`):

```bash
sudo systemctl enable --now agathodaemond@staging-smoke.socket
```

> **Note on `agathodaemond` socket activation:** `agathodaemond@.socket` reserves `/run/agd/%i.sock` with `0660` permissions (`agd:agd`) for systemd socket-triggered wakeup. `agathodaemond` currently binds `--socket /run/agd/%i.sock` directly on start (it does not yet consume `LISTEN_FDS` file-descriptor passing).

If you enable optional flags (`--ed25519-pub-b64`, `--kid`, `--upstream-openai-url`, `--github-webhook-secret`, `--conceptd-url`, `--allow-loopback-upstream`, `--allow-loopback-conceptd`), add a systemd drop-in via `sudo systemctl edit agd-gateway.service`.

---

## 3. Outbound-Only Cloudflare Tunnel Setup

1. Authenticate `cloudflared` and create a tunnel:
   ```bash
   cloudflared tunnel login
   cloudflared tunnel create agd-staging
   cloudflared tunnel route dns agd-staging api.example.com
   ```
2. Copy `deploy/cloudflared.yml.example` to `/etc/cloudflared/config.yml` (`chmod 0600`), filling in the generated tunnel UUID and credentials JSON path.
3. Ensure host firewall blocks all inbound ports to `8090` (`agd-gateway` listens on `127.0.0.1:8090`; `cloudflared` connects outbound only).
4. Start the tunnel service:
   ```bash
   sudo cloudflared service install
   sudo systemctl enable --now cloudflared
   ```

---

## 4. Key Rotation

- **Tenant API keys (`/etc/agd/api-keys.txt`):** Add the new `<tenant_id>:<new_key>` line alongside the old key, restart `agd-gateway` (`sudo systemctl restart agd-gateway.service`), migrate callers, then remove the old key line and restart again.
- **Pinned Ed25519 JWT signing keys (`--ed25519-pub-b64` / `--kid`):** Update `AGD_ED25519_PUB_B64` and bump `AGD_KID` in `/etc/agd/gateway.env` (and any systemd drop-in), restart `agd-gateway.service`, then begin signing tokens with the new `kid`.
- **Upstream OpenAI & GitHub webhook secrets:** Rotate `AGD_UPSTREAM_API_KEY` or `AGD_GITHUB_WEBHOOK_SECRET` in `/etc/agd/gateway.env` (`chmod 0640`), then run `sudo systemctl restart agd-gateway.service`.

---

## 5. ZDR & Staging Smoke Verification

Run the bundled smoke script against localhost or the Cloudflare Tunnel endpoint:

```bash
AGD_API_KEY="REPLACE_WITH_STAGING_KEY" \
GATEWAY_URL="http://127.0.0.1:8090" \
  ./deploy/smoke_staging.sh
```

The smoke script verifies:
1. `GET /health` -> `200`
2. `GET /v1/models` -> `200` with `X-Agd-Zdr: enforced` and `X-Agd-Training: disabled`
3. `POST /v1/chat/completions` (`stream: false`, Rust `gcd` spec) -> `200` with `X-Agd-Zero-Token-Hit: true`
4. `POST /v1/chat/completions` (`stream: true`, Rust `gcd` spec) -> `200` SSE stream ending with `data: [DONE]`
5. `POST /v1/shared/public_motifs/poison` -> `405` (confirms shared pool is strictly read-only)

---

## 6. Live R2 / S3 `aex-home-s3` Bucket Smoke Test

To verify durable restart and fencing against a live Cloudflare R2 or S3-compatible bucket using `crates/agd-runtime/tests/homed.rs` (`real_bucket_restart_and_takeover`):

```bash
set -a
source /etc/agd/gateway.env
set +a

# Ensure CNT_S3_ACCESS_KEY and CNT_S3_SECRET_KEY are exported alongside CNT_S3_ENDPOINT and CNT_S3_BUCKET:
export CNT_S3_ACCESS_KEY="${CNT_S3_ACCESS_KEY:-${CNT_S3_ACCESS_KEY_ID}}"
export CNT_S3_SECRET_KEY="${CNT_S3_SECRET_KEY:-${CNT_S3_SECRET_ACCESS_KEY}}"

cargo test -p agd-runtime --test homed -- --ignored
```

> Each ignored test invocation writes under a unique `agd-test/restart-<pid>-<nanos>/` prefix in `CNT_S3_BUCKET`.
