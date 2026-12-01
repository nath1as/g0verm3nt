# Accounts, sign-in and tokens

*Spec for the website (`web/`), for `golem login`, and for whatever sits in front of a hosted daemon. Read `docs/INFRASTRUCTURE.md` first. Part A is the contract between components. Part B is the build brief for the website.*

## Part A: contract

### A1. Decisions

| Topic | Decision |
|---|---|
| Sign-in methods | Email link, Google, GitHub. No passwords. |
| Sign-up | Open. Signing in for the first time creates the account. |
| Hosted tenant | Created when the user redeems an invite code. Later, created when a subscription starts; the schema allows both. |
| Provider API keys | Never pass through the website. They are entered in golem and go to the daemon. |
| Where the mind runs | Not live yet. A tenant's `endpoint` is empty until hosting exists. |

### A2. Identity rules

- One user per **verified email address**, lower-cased.
- Google and GitHub sign-ins are accepted only when the provider reports the email as verified (Google: `email_verified`; GitHub: the primary address from `/user/emails` with `verified: true`). An OAuth sign-in whose verified email matches an existing user attaches to that user.
- An email-link sign-in proves the address by itself.

### A3. Browser sessions

- Opaque 256-bit random token in cookie `__Host-session`: `HttpOnly; Secure; SameSite=Lax; Path=/`. Only its SHA-256 hash is stored.
- 30 days, extended on use (at most once a day).
- State-changing requests require the `Origin` header to match the site.

### A4. Email links

- `POST /auth/email` with an address and a Turnstile token. The response is the same whether or not the address has an account.
- Token: 256 bits random, stored hashed, valid 15 minutes, single use.
- The link opens a page with a "Sign in" button; the token is consumed by the **POST** from that button, not by the GET. Mail scanners that open links must not burn the token.
- Limits: 5 per address per hour, 20 per IP per hour.
- Sending goes through an `EmailSender` interface with two adapters: `console` (development: logs the link) and one HTTP provider. **Open choice for the owner: which email provider**, plus SPF and DKIM records for the domain.

### A5. OAuth

- Authorization-code flow with PKCE and a `state` value held in a short-lived cookie.
- Scopes: Google `openid email`; GitHub `user:email`.
- No provider tokens are stored after sign-in.

### A6. Device login for golem (RFC 8628 shape)

| Step | Call | Result |
|---|---|---|
| 1 | `POST /api/device/code` `{ "client_name": "golem on <host>" }` | `{ device_code, user_code, verification_uri, verification_uri_complete, expires_in: 600, interval: 5 }` |
| 2 | User opens `verification_uri_complete`, signs in if needed, sees the device name and code, clicks Approve or Deny | |
| 3 | Golem polls `POST /api/device/token` `{ device_code }` | `400 {"error": "authorization_pending" \| "slow_down" \| "access_denied" \| "expired_token"}` or `200 { refresh_token, device_id }` |

- `user_code`: 8 characters from `BCDFGHJKLMNPQRSTVWXZ`, shown as `XXXX-XXXX`. `device_code`: 256 bits. Both stored hashed.
- The approval page never approves from a GET, and shows the code so the user can compare it with the terminal.
- `refresh_token`: 256 bits, stored hashed against the device row, not rotated, valid until revoked. The dashboard lists devices and can revoke each.
- Golem stores it in `$XDG_CONFIG_HOME/golem/credentials.json` (default `~/.config/golem/`), mode `0600`.

### A7. Access tokens

`POST /api/token` with `Authorization: Bearer <refresh_token>`:

| Case | Response |
|---|---|
| Device revoked or unknown | `401 {"error":"invalid_token"}` |
| User has no tenant | `403 {"error":"no_tenant"}` |
| Tenant suspended | `403 {"error":"tenant_suspended"}` |
| Tenant has no endpoint yet | `503 {"error":"hosting_unavailable"}` |
| OK | `200 { access_token, expires_in: 300, endpoint }` |

The access token is a JWT signed with **Ed25519** (`alg: EdDSA`, header `kid`):

| Claim | Value |
|---|---|
| `iss` | `https://xenosynthesis.com` |
| `aud` | `agd-gateway` |
| `sub` | tenant id |
| `uid` | user id |
| `did` | device id |
| `iat`, `exp` | `exp = iat + 300` |
| `jti` | random |

- The private key is a Worker secret. Public keys are served at `/.well-known/jwks.json`.
- Golem presents the token in the WebSocket upgrade request: `Authorization: Bearer <access_token>`.
- **The verifier in front of the daemon** checks signature against pinned public keys, `iss`, `aud`, `exp` (30 s leeway), and routes by `sub`. It makes no call back to the website. It closes connections after 24 hours so a revoked device cannot stay connected indefinitely; golem reconnects with a fresh token. The daemon itself never sees a token.

### A8. Tenants and invites

- `POST /api/invite/redeem` (signed-in, from the dashboard) with a code creates the user's tenant: `status = active`, `source = invite`, `endpoint = NULL`. One tenant per user.
- Invite codes: 16 characters, stored hashed, with `max_uses`, `uses`, optional expiry.
- Admins are the addresses in the `ADMIN_EMAILS` variable. An admin page creates invite codes and lists users and tenants.
- Deleting an account deletes the user's rows, revokes devices, and writes a row to `tenant_deletions` for the hosting side to act on.

### A9. Database (D1)

```sql
users(id TEXT PRIMARY KEY, email TEXT NOT NULL UNIQUE, display_name TEXT, created_at INTEGER NOT NULL);
identities(provider TEXT NOT NULL, provider_user_id TEXT NOT NULL, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, created_at INTEGER NOT NULL, PRIMARY KEY(provider, provider_user_id));
sessions(id_hash TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, last_seen_at INTEGER NOT NULL);
email_tokens(token_hash TEXT PRIMARY KEY, email TEXT NOT NULL, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, used_at INTEGER);
devices(id TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, name TEXT NOT NULL, refresh_hash TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, last_used_at INTEGER, revoked_at INTEGER);
device_codes(device_code_hash TEXT PRIMARY KEY, user_code_hash TEXT NOT NULL UNIQUE, client_name TEXT NOT NULL, status TEXT NOT NULL, user_id TEXT REFERENCES users(id) ON DELETE CASCADE, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, last_polled_at INTEGER);
invites(code_hash TEXT PRIMARY KEY, created_by TEXT NOT NULL, max_uses INTEGER NOT NULL, uses INTEGER NOT NULL DEFAULT 0, expires_at INTEGER, created_at INTEGER NOT NULL);
tenants(id TEXT PRIMARY KEY, user_id TEXT NOT NULL UNIQUE REFERENCES users(id), status TEXT NOT NULL, source TEXT NOT NULL, endpoint TEXT, created_at INTEGER NOT NULL);
tenant_deletions(tenant_id TEXT PRIMARY KEY, requested_at INTEGER NOT NULL, completed_at INTEGER);
rate_limits(key TEXT NOT NULL, window_start INTEGER NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(key, window_start));
```

Times are Unix seconds. Ids are random 128-bit values, hex or base32. Every lookup used by a request path has an index (D1 bills rows scanned).

## Part B: website build brief

### B1. Stack
- SvelteKit (Svelte 5, TypeScript) with `@sveltejs/adapter-cloudflare`, D1 binding `DB`, `pnpm`.
- All of it under `web/`, self-contained: its own `package.json`, `wrangler` config, `README.md`, `.gitignore`. Nothing in `web/` may import from outside it. It will become its own repository.
- Secrets in `.dev.vars` (ignored by git) with a committed `.dev.vars.example` listing every variable: OAuth client ids and secrets, `JWT_PRIVATE_JWK`, `JWT_KID`, `TURNSTILE_SECRET`, `EMAIL_PROVIDER`, `EMAIL_API_KEY`, `EMAIL_FROM`, `ADMIN_EMAILS`.
- Keep dependencies few. Use WebCrypto for hashing, random values and Ed25519. A small OAuth helper library is fine if it runs on Workers; otherwise write the two flows directly.

### B2. Pages

| Route | Content |
|---|---|
| `/` | Landing: what it is, how it works (mind on our servers, hands on your machine, your own model provider), early-access state, link to sign in. Prerendered. |
| `/docs` | Install golem, `golem login`, connecting a provider. Prerendered. Mark anything not yet built as "coming". |
| `/privacy`, `/terms` | Placeholders that say "draft, not yet published". Do not paste the internal draft. |
| `/signin` | Email field, Google and GitHub buttons. |
| `/auth/email/verify` | The confirm-button page. |
| `/device` | Device approval. |
| `/dashboard` | Account, tenant state (none: invite form; active with no endpoint: "hosting is not live yet"), devices with revoke, delete account. |
| `/admin` | Invites, users, tenants. Admins only. |

### B3. Copy rules
- State only what exists. No performance or cost claims, no "use your subscription" claim, no customer logos or testimonials.
- Brand: **xenosynthesis** (company), **golem** (terminal client). Plain, direct wording.

### B4. Look
- Minimal and fast: dark background, one accent colour, system and monospace fonts, no web-font downloads, no client-side analytics, no images required for layout.
- Works without JavaScript for the landing and docs pages.
- Responsive; passes basic accessibility checks (labels, contrast, focus states).

### B5. Security
- Headers: a strict Content-Security-Policy (no inline scripts beyond what SvelteKit needs with nonces or hashes), `Referrer-Policy: strict-origin-when-cross-origin`, `X-Content-Type-Options: nosniff`, frame-ancestors none.
- Compare secrets and hashes in constant time. Never log tokens, codes or email-link URLs outside the development `console` adapter.

### B6. Tests and acceptance
- `pnpm check`, `pnpm lint` (if configured) and `pnpm test` pass; `pnpm build` succeeds.
- Unit tests (Vitest) with a local D1 or an in-memory SQLite stand-in for: email-link issue and single-use consume, expiry, rate limit; device flow through every state including `slow_down` and expiry; token endpoint for every row of the A7 table; JWT signs and verifies against the JWKS output, with correct claims; account linking by verified email and refusal of unverified provider emails; invite redeem including exhausted and expired codes; account deletion.
- `pnpm dev` serves the site locally with the `console` email adapter, and a README section walks through signing in locally by email link.
- **Do not deploy, and do not create any Cloudflare resources.** Deployment is the owner's step.
