# Accounts, sign-in and tokens

*Revision 2 (2026-12-01): sign-in and the account database move to Supabase. Spec for the website (`web/`), for `golem login`, and for whatever sits in front of a hosted daemon. Read `docs/INFRASTRUCTURE.md` first. Part A is the contract between components. Part B is the build brief for the website.*

## Part A: contract

### A1. Decisions

| Topic | Decision |
|---|---|
| Sign-in methods | Email link, Google, GitHub. No passwords. **Handled by Supabase Auth.** |
| Account database | **Supabase Postgres.** Cloudflare D1 is not used. |
| Site hosting | SvelteKit on a Cloudflare Worker, unchanged. |
| Sign-up | Open. Signing in for the first time creates the account. |
| Hosted tenant | Created when the user redeems an invite code. Later, created when a subscription starts; the schema allows both. |
| Golem device login and access tokens | **Ours**, in the Worker. The mind side verifies our token and never depends on Supabase. |
| Provider API keys | Never pass through the website. They are entered in golem and go to the daemon. |
| Where the mind runs | Not live yet. A tenant's `endpoint` is empty until hosting exists. |

### A2. Identity

- The user record is Supabase's `auth.users` row; its `id` (a UUID) is the user id everywhere.
- Supabase links Google, GitHub and email-link sign-ins that share a verified email to one user. Keep that default; do not enable sign-ins with unverified emails.

### A3. Browser sessions

- Use `@supabase/ssr` with the PKCE flow. Session cookies are set and refreshed **server-side** in `hooks.server.ts`; cookies are `HttpOnly`, `Secure`, `SameSite=Lax`.
- On the server, trust only a validated user (`auth.getUser()` or verified claims), never the unvalidated session object.
- State-changing requests require the `Origin` header to match the site (SvelteKit's built-in check stays on).

### A4. Email links

- `/signin` posts the address to a server action that calls `signInWithOtp`. The response is the same whether or not the address has an account.
- **Mail scanners must not burn the link.** The Supabase email template is changed to point at our site with a token hash: `{{ .SiteURL }}/auth/confirm?token_hash={{ .TokenHash }}&type=email`. That page shows a "Sign in" button; the **POST** from the button calls `verifyOtp({ token_hash, type })`. A GET never consumes the token.
- Supabase applies its own rate limits. Its built-in mail sender is for testing only (a few messages an hour); a real mail provider is configured in Supabase before public launch. **Open choice for the owner: which provider**, plus SPF and DKIM.
- Bot check: Turnstile through Supabase Auth's CAPTCHA setting when the owner enables it; the form passes the token through. Off in local development.

### A5. Google and GitHub

- `signInWithOAuth` with a redirect to `/auth/callback`, which exchanges the code server-side.
- The OAuth apps are registered by the owner and configured in the Supabase dashboard, not in our code.

### A6. Device login for golem (RFC 8628 shape)

| Step | Call | Result |
|---|---|---|
| 1 | `POST /api/device/code` `{ "client_name": "golem on <host>" }` | `{ device_code, user_code, verification_uri, verification_uri_complete, expires_in: 600, interval: 5 }` |
| 2 | User opens `verification_uri_complete`, signs in if needed, sees the device name and code, clicks Approve or Deny | |
| 3 | Golem polls `POST /api/device/token` `{ device_code }` | `400 {"error": "authorization_pending" \| "slow_down" \| "access_denied" \| "expired_token"}` or `200 { refresh_token, device_id }` |

- `user_code`: 8 characters from `BCDFGHJKLMNPQRSTVWXZ`, shown as `XXXX-XXXX`. `device_code`: 256 bits. Both stored hashed (SHA-256).
- The approval page never approves from a GET, and shows the code so the user can compare it with the terminal.
- `refresh_token`: 256 bits, stored hashed against the device row, not rotated, valid until revoked. The dashboard lists devices and can revoke each. (This is our token, unrelated to Supabase's session refresh token.)
- Golem stores it in `$XDG_CONFIG_HOME/golem/credentials.json` (default `~/.config/golem/`), mode `0600`.
- Limits on these endpoints (ours, in the `rate_limits` table): 10 code requests per IP per hour; polling faster than `interval` returns `slow_down`.

### A7. Access tokens

`POST /api/token` with `Authorization: Bearer <refresh_token>`:

| Case | Response |
|---|---|
| Device revoked or unknown | `401 {"error":"invalid_token"}` |
| User has no tenant | `403 {"error":"no_tenant"}` |
| Tenant suspended | `403 {"error":"tenant_suspended"}` |
| Tenant has no endpoint yet | `503 {"error":"hosting_unavailable"}` |
| OK | `200 { access_token, expires_in: 300, endpoint }` |

The access token is a JWT signed by **our** key with **Ed25519** (`alg: EdDSA`, header `kid`):

| Claim | Value |
|---|---|
| `iss` | `https://xenosynthesis.com` |
| `aud` | `agd-gateway` |
| `sub` | tenant id |
| `uid` | user id (Supabase UUID) |
| `did` | device id |
| `iat`, `exp` | `exp = iat + 300` |
| `jti` | random |

- `endpoint` is a WebSocket URL (`wss://…`). Clients refuse anything but `wss://`, except `ws://` to a loopback host for tests.
- The private key is a Worker secret. Public keys are served at `/.well-known/jwks.json`.
- Golem presents the token in the WebSocket upgrade request: `Authorization: Bearer <access_token>`.
- **The verifier in front of the daemon** checks signature against pinned public keys, `iss`, `aud`, `exp` (30 s leeway), and routes by `sub`. It makes no call back to the website or to Supabase. It closes connections after 24 hours so a revoked device cannot stay connected indefinitely; golem reconnects with a fresh token. The daemon itself never sees a token.

### A8. Tenants and invites

- `POST /api/invite/redeem` (signed-in, from the dashboard) with a code creates the user's tenant: `status = active`, `source = invite`, `endpoint = NULL`. One tenant per user. Redeeming must be atomic (a single SQL function or statement that checks and increments `uses`).
- Invite codes: 16 characters, stored hashed, with `max_uses`, `uses`, optional expiry.
- Admins are the addresses in the `ADMIN_EMAILS` variable. An admin page creates invite codes and lists users and tenants.
- Deleting an account writes a row to `tenant_deletions` for the hosting side to act on, then deletes the Supabase user (`auth.admin.deleteUser`), which cascades to our rows.

### A9. Database (Supabase Postgres, `public` schema)

```sql
devices(id uuid primary key default gen_random_uuid(), user_id uuid not null references auth.users(id) on delete cascade, name text not null, refresh_hash text not null unique, created_at timestamptz not null default now(), last_used_at timestamptz, revoked_at timestamptz);
device_codes(device_code_hash text primary key, user_code_hash text not null unique, client_name text not null, status text not null check (status in ('pending','approved','denied')), user_id uuid references auth.users(id) on delete cascade, created_at timestamptz not null default now(), expires_at timestamptz not null, last_polled_at timestamptz);
invites(code_hash text primary key, created_by uuid not null, max_uses int not null, uses int not null default 0, expires_at timestamptz, created_at timestamptz not null default now());
tenants(id uuid primary key default gen_random_uuid(), user_id uuid not null unique references auth.users(id) on delete cascade, status text not null check (status in ('active','suspended')), source text not null check (source in ('invite','subscription')), endpoint text, created_at timestamptz not null default now());
tenant_deletions(tenant_id uuid primary key, requested_at timestamptz not null default now(), completed_at timestamptz);
rate_limits(key text not null, window_start timestamptz not null, count int not null, primary key (key, window_start));
```

- **Row-level security is enabled on every table with no policies**, so the browser-facing keys can read and write nothing. All access is from the Worker with the service-role (secret) key. The browser never queries the database.
- Indexes on `devices(user_id)` and `device_codes(expires_at)`.
- Migrations live in `web/supabase/migrations/` in Supabase CLI format.

### A10. Keeping the free project awake

Free Supabase projects pause after a period without activity. The Worker has a daily scheduled trigger that runs one trivial query. (Confirm the current pause rule on Supabase's pricing page.)

## Part B: website build brief

### B1. Stack
- SvelteKit (Svelte 5, TypeScript) with `@sveltejs/adapter-cloudflare`, `@supabase/supabase-js` and `@supabase/ssr`, `pnpm`.
- All of it under `web/`, self-contained: its own `package.json`, `wrangler` config, `README.md`, `.gitignore`. Nothing in `web/` may import from outside it. It will become its own repository.
- **Data access goes through one interface** (for example `Store`) with two implementations: one over the Supabase client, and an in-memory one for tests. Route handlers and the auth logic depend on the interface only.
- Secrets in `.dev.vars` (ignored by git) with a committed `.dev.vars.example` listing every variable: `PUBLIC_SUPABASE_URL`, `PUBLIC_SUPABASE_ANON_KEY`, `SUPABASE_SERVICE_ROLE_KEY`, `JWT_PRIVATE_JWK`, `JWT_KID`, `ADMIN_EMAILS`, `PUBLIC_TURNSTILE_SITE_KEY` (optional).
- The service-role key is used only in server code. A test or lint rule must fail if it is imported from anything that can reach the browser bundle (SvelteKit's `$env/static/private` / `$env/dynamic/private` enforce this; use them).
- Keep dependencies few. Use WebCrypto for hashing, random values and Ed25519.

### B2. Pages

| Route | Content |
|---|---|
| `/` | Landing: what it is, how it works (mind on our servers, hands on your machine, your own model provider), early-access state, link to sign in. Prerendered. |
| `/docs` | Install golem, `golem login`, connecting a provider. Prerendered. Mark anything not yet built as "coming". |
| `/privacy`, `/terms` | Placeholders that say "draft, not yet published". Do not paste the internal draft. |
| `/signin` | Email field, Google and GitHub buttons. |
| `/auth/confirm` | The confirm-button page for email links. |
| `/auth/callback` | OAuth code exchange. |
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
- Headers: a strict Content-Security-Policy (no inline scripts beyond what SvelteKit needs with nonces or hashes; `connect-src` limited to self and the Supabase project URL), `Referrer-Policy: strict-origin-when-cross-origin`, `X-Content-Type-Options: nosniff`, frame-ancestors none.
- Compare secrets and hashes in constant time. Never log tokens or codes.

### B6. Tests and acceptance
- `pnpm check`, `pnpm lint` (if configured) and `pnpm test` pass; `pnpm build` succeeds.
- Unit tests (Vitest) against the in-memory store for: device flow through every state including `slow_down` and expiry; token endpoint for every row of the A7 table; JWT signs and verifies against the JWKS output, with correct claims; invite redeem including exhausted and expired codes, and two concurrent redeems of a one-use code; device revoke; account deletion writes `tenant_deletions`; admin gate.
- The Supabase Auth calls (email link, OAuth, session) are thin wrappers; test the server logic around them with a mocked auth client (confirm page consumes only on POST; unauthenticated access to `/dashboard`, `/device`, `/admin` redirects to `/signin`).
- The SQL migration is checked for syntax against a local Postgres or the Supabase CLI if either is available; if not, say so in the report.
- `pnpm dev` serves the landing, docs and sign-in pages locally without a Supabase project (sign-in shows a clear "not configured" message), and the README explains how to connect a project.
- **Do not deploy, and do not create any Cloudflare or Supabase resources.** Both are the owner's step.

### B7. Owner steps before first use (to be written into `web/README.md`)
1. Create a Supabase project; copy its URL and keys into `.dev.vars` and the Worker's secrets.
2. Apply `web/supabase/migrations/`.
3. In Supabase Auth: set the site URL and redirect URLs; enable Google and GitHub with the OAuth apps' credentials; change the magic-link email template to the `token_hash` link in A4.
4. Generate the Ed25519 signing key (`pnpm gen:jwk`) and store it as a Worker secret.
5. Set `ADMIN_EMAILS`.
