# Infrastructure: website, accounts and the hosted mind

*2026-12-01. Companion to `GOLEM-HOSTED-PLAN.md`. Prices and product limits are from web searches on this date, mostly third-party guides, and from memory where marked; confirm on the vendors' pricing pages before committing money.*

## 0a. Update 2026-12-02: the library side of hosting exists

aeXistence now has a store whose home is an S3-compatible bucket (Cloudflare R2 included), with fencing, a durability contract, cold start by ranged reads (reported 537 ms for a 1 GiB History at 50 ms per request), usage, export, deletion and shared read-only Histories. See `docs/aexistence-capability-map.md`. The decision below ("distributed aeXistence comes first") is therefore largely met; hosting now waits on our side: `agd-aex` opening a homed store, a test against a real bucket, the token-verifying front door, where the key vault lives, and deployment to scale-to-zero containers.

## 0. Decision update (2026-12-01, later the same day)

The owner decided **not to launch on a rented server**. Distributed aeXistence comes first, and the mind will be hosted on scale-to-zero infrastructure once a History can live in object storage. Rework of the daemon is not a constraint.

What this changes in this document:

- Sections 2.3, 2.4 and the node rows of sections 4 and 6 describe the shared-server option. They are kept as the costed alternative, not the plan.
- The target for the mind is a scale-to-zero container per tenant (Cloudflare Containers fits the daemon as a long-lived process; it bills memory only while awake and CPU by actual use). It needs the aeXistence object-storage backend so the store survives a sleep.
- Preparatory work proceeds now and is the same under either hosting: protocol v1, golem, the website and accounts, the effector, runtime credentials.
- **Sign-in and the account database use Supabase** (Auth and Postgres, free tier) instead of hand-written sign-in on Cloudflare D1. The site still runs on a Cloudflare Worker; golem's device login and access tokens stay ours. Section 2.1's D1 and sign-in rows are superseded by `docs/specs/AUTH.md` revision 2.
- Build order in section 7: chunks 5 and 8 (gateway with systemd units, node deployment) are on hold until the hosting target is ready. Chunk 5 keeps only the part that is hosting-independent: token verification and the WebSocket endpoint in front of a daemon.

Estimated cost per tenant per month, for a tenant active 40 hours (estimates; server capacity is unmeasured, prices from third-party guides):

| Hosting | Compute | Notes |
|---|---|---|
| Shared server, well filled | About €0.05–0.10 | Cheapest, but you pay for the whole box when it is nearly empty, and you maintain it |
| Scale-to-zero container | About $0.10–0.15 | $5/month platform base; nothing to maintain; needs the object-storage backend |
| Functions (Lambda-style) | About $1.20 | Bills wall-clock time spent waiting on the LLM; needs a stateless turn loop as well |

## 1. Summary

- **Everything except the mind is serverless on Cloudflare**, on the free tier at first: the website, accounts, login for golem, and the proxy in front of the mind.
- **The mind runs on one small rented server** with a local disk. It cannot be serverless today, because the daemon is a long-lived process over an on-disk aeXistence store, and Cloudflare's container product loses its disk whenever an instance sleeps.
- **On that server, each tenant's daemon starts on connect and exits when idle**, so one box holds many tenants.
- **Expected cost at the start: one small server per month, plus nothing on Cloudflare.** The first paid Cloudflare step is $5 per month.

## 2. The parts

```text
                Cloudflare (serverless)                        one rented server ("node")
┌───────────────────────────────────────────────┐   ┌──────────────────────────────────────┐
│ xenosynthesis.com      SvelteKit on a Worker  │   │ cloudflared (outbound tunnel only)   │
│   landing, docs, sign-in, dashboard           │   │ agd-gateway  verifies token, routes  │
│   API: accounts, golem login, tokens          │   │   └► /run/agd/<tenant>.sock          │
│ D1 database            accounts, devices      │   │ agathodaemond@<tenant>  (systemd,    │
│ n1.xenosynthesis.com   proxied WebSocket ─────┼──►│   starts on connect, exits when idle)│
│ R2 bucket              encrypted backups ◄────┼───│ /var/lib/agd/<tenant>/  aeXistence   │
└───────────────────────────────────────────────┘   └──────────────────────────────────────┘
        ▲ browser                 ▲ golem (WSS, agd-proto frames)          │
        user                      user's machine                           └──► user's LLM provider
```

### 2.1 Website and accounts (`web/`)

| Choice | Reason |
|---|---|
| **SvelteKit with the Cloudflare adapter**, one Worker | The landing and docs pages are prerendered static files, which Cloudflare serves free. The same deploy holds the server endpoints for sign-in and the API. Vanilla would do for a landing page alone, but sign-up and a dashboard from the start means forms, sessions and state, which is where Svelte earns its place. |
| **D1** (Cloudflare's SQLite) | Accounts, sessions, devices, invite codes, tenant-to-node mapping. Free up to 5 GB. |
| **Sign in with GitHub and Google** | No passwords to store and no email-sending service to run. Email links can be added later. |
| **Turnstile** on sign-up | Free bot check. |
| **Invite codes gate provisioning** | Anyone can create an account, but a tenant on our server is created only with an invite, until billing and abuse controls exist. Our compute is the thing to protect. |

Pages at launch: landing, docs/install, sign-in, dashboard (devices, usage, delete account), device approval page for golem login.

**The website never sees provider API keys.** Keys are entered in golem with `/login` and go straight to the tenant's daemon and its vault. That keeps one fewer system holding secrets.

### 2.2 Logging golem in

1. `golem login` asks the API for a device code and opens `xenosynthesis.com/device`.
2. The user, signed in on the website, approves the device.
3. Golem receives a long-lived refresh token (stored in a `0600` file) and from then on fetches a short-lived access token before connecting.
4. The access token is a signed token (Ed25519) carrying the tenant id and node name, valid for a few minutes.

### 2.3 Connecting golem to the mind

- Golem opens a WebSocket to the node's hostname (`n1.xenosynthesis.com`), which is proxied by Cloudflare and reaches the server through an outbound Cloudflare Tunnel. The server has no open inbound ports.
- `agd-gateway` on the node verifies the token offline with the public key. **No Worker and no database sit in the data path**, so a session costs Cloudflare one request and adds one proxy hop.
- The gateway forwards agd-proto frames to that tenant's Unix socket. The daemon is unchanged apart from protocol v1.

### 2.4 The node

| Piece | Design |
|---|---|
| Server | A small VPS or dedicated box with NVMe, in the region nearest the first users. |
| Per-tenant daemon | systemd template units: `agathodaemond@<tenant>.socket` and `.service`. The socket unit starts the daemon on the first connection; the daemon exits after an idle period. This gives hibernation without writing a spawner. |
| Isolation | Each instance runs as its own system user with its own state directory, no new privileges, a read-only system, and memory and CPU limits. No tenant code runs here (tools run in golem), so process isolation is sufficient. |
| Scheduled intentions | On idle exit the daemon records its next wake time; a systemd timer starts it then. |
| Key vault | Per-tenant provider keys encrypted with a node master key that is supplied as a systemd credential and is not in backups. |
| Backups | Nightly encrypted snapshot of the stores to R2, with a restore test. R2 charges no egress. |
| Updates | One binary; restart instances when idle. |

## 3. Why the mind is not serverless, and how it could become so

- Cloudflare Containers scale to zero and bill per 10 ms, but **nothing on a container's disk survives a sleep**, and persistent volumes were reported in 2025 as not planned for the near term. Later sources in 2026 still say the same. Restoring a store from object storage on every wake would be slow and costly in transfer.
- A per-tenant machine with a volume at another provider is possible, but a shared box is cheaper per tenant once there are more than a handful, and simpler with one.
- **The route to a serverless mind is through aeXistence**: a store backend that keeps its data in object storage with a small local cache. With that, a daemon instance holds no state of its own and can run on any scale-to-zero platform. This goes into the aeXistence brief as a long-term item; it is not needed to launch.

## 4. Cost

| Stage | Cloudflare | Node | Notes |
|---|---|---|---|
| You alone | Free tier | One small server, a few euros per month (from memory; a cited comparison uses a "€4 box") | Domain already owned |
| Tens of users | Free tier likely still enough (100,000 requests/day) | Same server | Each idle tenant costs only disk |
| Hundreds of users | Workers Paid, $5/month | One or two servers | Capacity per server is unmeasured; chunk T2 measures memory per active tenant |
| Later | Same | Add nodes per region; tenant-to-node mapping is already in the token | Consider the serverless mind when aeXistence supports it |

Things that keep cost down by design: tools run on the user's machine; idle daemons are stopped; no Worker in the data path; backups to storage without egress fees; no email service.

Not included: payment processing. When billing is added, a merchant-of-record service (one that sells on your behalf and handles sales tax and VAT) costs a few percent more than a plain processor and removes the tax paperwork.

## 5. Repository layout

| Folder | Contents | Future |
|---|---|---|
| `web/` | SvelteKit site, Worker endpoints, D1 migrations | Its own repository |
| `golem/` | Own Cargo workspace: `agd-proto`, `agd-client`, `golem` | Its own repository; the core depends on its protocol crates |
| `crates/` | The private core, plus `agd-gateway` | Stays private |
| `deploy/` | systemd units, tunnel config, backup and provisioning scripts for the node | Stays private |

## 6. What you have to do yourself

These need your accounts or spend money, so I prepare everything up to them and stop:

1. Cloudflare account; move `xenosynthesis.com` DNS to Cloudflare if it is not there.
2. A Cloudflare API token for deploys, kept in your shell, not in the repo.
3. Create the OAuth apps at GitHub and Google (client id and secret).
4. Rent the server and give it your SSH key.
5. Run the deploy commands, or tell me explicitly to run them.

## 7. Build order (replaces section 13 of the plan)

| # | Chunk | Model |
|---|---|---|
| 1 | Protocol v1: handshake, two-way envelope, push (C4) | Fable spec, Sonnet |
| 2 | Auth and token design: sessions, device flow, token format, D1 schema | Fable spec |
| 3 | `web/`: landing, sign-in, dashboard, device page, API | Sonnet; Haiku for copy and static pages |
| 4 | WebSocket transport in `agd-client`; `golem login` | Sonnet |
| 5 | `agd-gateway` and systemd units; local end-to-end test with a fake token issuer | Fable spec, Sonnet |
| 6 | Effector (E1–E3), so the hosted daemon's tools run in golem | Fable spec and review, Sonnet |
| 7 | Runtime credentials and vault (P1, P4): `/login` in golem | Fable spec, Sonnet |
| 8 | `deploy/`: node setup, tunnel, backups; first deployment (yours to trigger) | Sonnet, Fable review |
| 9 | Command registry and slash commands (C5–C13), ChatGPT sign-in (P3) | As in the plan |

Chunks 3 and 4–5 can run in parallel once 1 and 2 are specified. You can use the hosted service yourself after chunk 8; until chunk 7 lands, your tenant's provider key can be set on the node by hand.

## Sources

- [Cloudflare blog: Containers in public beta](https://blog.cloudflare.com/containers-are-available-in-public-beta-for-simple-global-and-programmable/)
- [DevClass: Cloudflare container platform preview and its limitations](https://devclass.com/2025/07/01/cloudflare-container-platform-in-public-preview-with-scale-to-zero-pricing-some-initial-limitations/)
- [Sliplane: Cloudflare Containers in 2026](https://sliplane.io/blog/cloudflare-released-containers-everything-you-need-to-know)
- [bex.co: Cloudflare Containers vs a €4 Hetzner box](https://bex.co/blog/2026/08/21/cloudflare-containers-vs-hetzner-fleet-cost-architecture)
- [Cloudflare pricing](https://www.cloudflare.com/pricing.md)
- [flarelog: Workers pricing 2026](https://flarelog.dev/cloudflare-workers-pricing)
- [cloudhim: Workers free plan limits](https://www.cloudhim.com/cloudflare/cloudflare-workers-free-plan-limits)
- [appstackinsider: Workers, KV and D1 costs](https://appstackinsider.com/insights/cloudflare-workers-pricing/)
