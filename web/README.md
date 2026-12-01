# xenosynthesis website

SvelteKit (Svelte 5, TypeScript) on a Cloudflare Worker (`@sveltejs/adapter-cloudflare`), with Supabase for
sign-in (Supabase Auth) and the account database (Postgres). Accounts, `golem login` (device flow) and the
Ed25519 access tokens are described in the auth spec (Revision 2); this folder is self-contained and will
become its own repository.

- Pages: `/` and `/docs` (prerendered, no JavaScript), `/privacy` and `/terms` (placeholders), `/signin`,
  `/auth/confirm`, `/auth/callback`, `/device`, `/dashboard`, `/admin`.
- API: `POST /api/device/code`, `POST /api/device/token`, `POST /api/token`, `POST /api/invite/redeem`,
  `GET /.well-known/jwks.json`.
- All data access goes through one `Store` interface (`src/lib/server/store/types.ts`) with a Supabase
  implementation and an in-memory one used by the tests (`tests/memory-store.ts`).

## Local development

```sh
pnpm install
pnpm dev            # http://localhost:5173
```

With no configuration the site still runs: the landing page, docs and `/signin` respond, and `/signin` says
that sign-in is not configured. Signing in needs a Supabase project (below). The API endpoints answer 503
until a project is connected.

Other commands:

```sh
pnpm check          # svelte-check / TypeScript
pnpm test           # Vitest (includes the SQL migration, run in an in-process Postgres)
pnpm build          # adapter-cloudflare build into .svelte-kit/cloudflare
pnpm gen:jwk        # generate the Ed25519 key pair, prints what to put in .dev.vars
```

### Connect a Supabase project (local development)

Use a project you created yourself (or `supabase start` if you run the Supabase CLI with Docker).

1. `cp .dev.vars.example .dev.vars` and fill in `PUBLIC_SUPABASE_URL`, `PUBLIC_SUPABASE_ANON_KEY`,
   `SUPABASE_SERVICE_ROLE_KEY` (Supabase dashboard, Settings, API). `.dev.vars` is git-ignored. Never commit it.
2. Apply the schema in `supabase/migrations/` (SQL editor, or `supabase db push` after `supabase link`).
3. `pnpm gen:jwk` and paste the two lines it prints (`JWT_PRIVATE_JWK`, `JWT_KID`) into `.dev.vars`.
4. In the Supabase dashboard, Auth, URL Configuration: set Site URL to `http://localhost:5173` and add
   `http://localhost:5173/auth/callback` to the redirect URLs.
5. Change the email templates (Auth, Email Templates) so that the link points at this site and carries the
   token hash. Change **both** "Magic Link" and "Confirm signup" (a first sign-in sends the latter):
   ```
   <a href="{{ .SiteURL }}/auth/confirm?token_hash={{ .TokenHash }}&type=email">Sign in</a>
   ```
6. Set `ADMIN_EMAILS` in `.dev.vars` to your address to reach `/admin`.

### Signing in locally by email link

1. `pnpm dev`, open `http://localhost:5173/signin`, enter an address, press "Send sign-in link".
2. Supabase's built-in mailer sends the message (a few per hour, for testing only). With the local
   Supabase CLI stack, open Inbucket instead (`http://localhost:54324`).
3. Open the link. The page shows a "Sign in" button. Press it. The token is used up by that POST, never by
   opening the page, so mail scanners cannot burn it.

There is no email adapter in this codebase: Supabase sends the mail, and a real mail provider (plus SPF and
DKIM for the domain) is configured in the Supabase dashboard before launch.

Cookies are `HttpOnly`, `SameSite=Lax` and `Secure`. On plain-http `localhost` the `Secure` flag is dropped
(Safari refuses Secure cookies there); everywhere else it is always set.

### Bot check (Turnstile)

Turnstile is enabled in Supabase (Auth, Attack Protection, CAPTCHA). Set `PUBLIC_TURNSTILE_SITE_KEY` and the
sign-in form shows the widget and passes the token to Supabase as `captchaToken`. Leave both unset in local
development. The check itself is performed by Supabase Auth, so there is no bypass switch in this code. The
widget needs JavaScript, so when it is on, email sign-in needs JavaScript too.

## Testing `golem login` by hand

```sh
curl -s -X POST localhost:5173/api/device/code -H 'content-type: application/json' -d '{"client_name":"golem on test"}'
# open verification_uri_complete in the browser, sign in, Approve, then:
curl -s -X POST localhost:5173/api/device/token -H 'content-type: application/json' -d '{"device_code":"..."}'
curl -s -X POST localhost:5173/api/token -H "authorization: Bearer <refresh_token>"   # 403 no_tenant until an invite is redeemed
```

Redeem an invite on the dashboard (create one on `/admin`). Until hosting exists a tenant has no endpoint, so
`/api/token` answers `503 {"error":"hosting_unavailable"}` and the dashboard says hosting is not live yet.

## Layout

```
src/lib/server/        server-only code (SvelteKit refuses to bundle it for the browser)
  store/               Store interface, Supabase store
  authflow.ts          thin wrappers over Supabase Auth, route guards
  device.ts tenant.ts tokenapi.ts jwt.ts crypto.ts ratelimit.ts config.ts supabase.ts web.ts
src/routes/            pages and API
supabase/migrations/   Postgres schema, RLS, SQL functions
keepalive/             tiny second Worker with a daily cron (see below)
scripts/gen-jwk.mjs    Ed25519 key generator
tests/                 Vitest
_headers               headers for prerendered pages (served by Workers Assets)
```

## Owner steps before first deploy

Nothing here has been done for you. No Cloudflare or Supabase resource exists yet.

1. **Supabase project.** Create it. Copy the URL, anon key and service-role key. Put the URL and anon key in
   `wrangler.jsonc` `vars` (replace the placeholders), and set the secret:
   `pnpm wrangler secret put SUPABASE_SERVICE_ROLE_KEY`.
2. **Schema.** Apply `supabase/migrations/` (SQL editor, or `supabase link` then `supabase db push`).
3. **Supabase Auth.** Set the Site URL to `https://xenosynthesis.com` and add
   `https://xenosynthesis.com/auth/callback` to the redirect URLs. Enable Google and GitHub with the OAuth
   apps' credentials (register the apps with the callback URL Supabase shows). Change the "Magic Link" and
   "Confirm signup" templates to the `token_hash` link above. Configure a real mail provider (SMTP) and SPF/DKIM
   for the sending domain. Optionally enable CAPTCHA (Turnstile) and put the site key in
   `PUBLIC_TURNSTILE_SITE_KEY`.
4. **Signing key.** `pnpm gen:jwk`. Set `JWT_KID` in `wrangler.jsonc` and store the private key:
   `pnpm wrangler secret put JWT_PRIVATE_JWK` (paste the JSON). Pin the public key (also served at
   `/.well-known/jwks.json`) in the gateway.
5. **Admins.** Set `ADMIN_EMAILS` (comma-separated) in `wrangler.jsonc` `vars`.
6. **Deploy the site.** `pnpm build` then `pnpm wrangler deploy`, and attach the domain `xenosynthesis.com`.
7. **Keep-alive Worker.** Free Supabase projects pause after a period of inactivity (confirm the current rule
   on Supabase's pricing page). In `keepalive/wrangler.jsonc` fill in `PUBLIC_SUPABASE_URL`, then from `keepalive/`:
   `pnpm wrangler secret put SUPABASE_SERVICE_ROLE_KEY` and `pnpm wrangler deploy`. It runs once a day.
   It is a separate Worker because the SvelteKit adapter owns the main Worker's entry and exposes only `fetch`.

## Notes

- Access tokens are signed with our own Ed25519 key, not Supabase's. `JWT_ISSUER` / `JWT_AUDIENCE` default to
  `https://xenosynthesis.com` / `agd-gateway`. Only one signing key is published at a time; rotating means
  deploying a new key and re-pinning in the gateway.
- Rate limits (`rate_limits` table): 10 device-code requests per IP per hour, 10 invite attempts and 30 code
  lookups per user per hour. Sign-in email limits are Supabase's.
- Security headers: CSP (nonces on dynamic pages, no scripts at all on prerendered ones), `frame-ancestors 'none'`,
  `nosniff`, `Referrer-Policy: strict-origin-when-cross-origin`, HSTS. The browser never calls Supabase, so
  `connect-src` is `'self'`.
