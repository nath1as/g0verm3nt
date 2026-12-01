// Applies the real Supabase migration to an in-process Postgres (PGlite) with a minimal stand-in for
// Supabase's auth schema and roles, and exercises the SQL functions.
import { beforeAll, describe, expect, it } from 'vitest';
import { PGlite } from '@electric-sql/pglite';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

const dir = join(import.meta.dirname, '..', 'supabase', 'migrations');
let db: PGlite;

const U1 = '00000000-0000-4000-8000-000000000001';
const U2 = '00000000-0000-4000-8000-000000000002';

beforeAll(async () => {
	db = new PGlite();
	await db.exec(`
		create role anon nologin; create role authenticated nologin; create role service_role nologin bypassrls;
		create schema auth;
		create table auth.users (id uuid primary key default gen_random_uuid(), email text);
		insert into auth.users (id, email) values ('${U1}', 'a@example.com'), ('${U2}', 'b@example.com');
	`);
	for (const f of readdirSync(dir).filter((x) => x.endsWith('.sql')).sort()) await db.exec(readFileSync(join(dir, f), 'utf8'));
});

const q = async <T = Record<string, unknown>>(sql: string, params: unknown[] = []) => (await db.query<T>(sql, params)).rows;

describe('supabase migration (A9)', () => {
	it('creates every table, with RLS enabled and no policies', async () => {
		const tables = ['devices', 'device_codes', 'invites', 'tenants', 'tenant_deletions', 'rate_limits'];
		const rows = await q<{ relname: string; relrowsecurity: boolean }>(
			`select c.relname, c.relrowsecurity from pg_class c join pg_namespace n on n.oid = c.relnamespace where n.nspname = 'public' and c.relkind = 'r'`
		);
		expect(rows.map((r) => r.relname).sort()).toEqual([...tables].sort());
		expect(rows.every((r) => r.relrowsecurity)).toBe(true);
		expect(await q(`select * from pg_policies where schemaname = 'public'`)).toEqual([]);
	});

	it('has the required indexes', async () => {
		const names = (await q<{ indexname: string }>(`select indexname from pg_indexes where schemaname = 'public'`)).map((r) => r.indexname);
		expect(names).toContain('devices_user_id_idx');
		expect(names).toContain('device_codes_expires_at_idx');
	});

	it('denies the browser-facing roles any table access', async () => {
		for (const role of ['anon', 'authenticated']) {
			for (const t of ['devices', 'device_codes', 'invites', 'tenants', 'tenant_deletions', 'rate_limits']) {
				const r = await q<{ ok: boolean }>(`select has_table_privilege('${role}', 'public.${t}', 'select') as ok`);
				expect(r[0].ok).toBe(false);
			}
		}
	});

	it('only service_role can execute the SQL functions', async () => {
		const sigs = ['public.redeem_invite(uuid, text)', 'public.rate_limit_hit(text, timestamptz)'];
		for (const f of sigs) {
			const row = async (role: string) => (await q<{ ok: boolean }>(`select has_function_privilege('${role}', '${f}', 'execute') as ok`))[0].ok;
			expect(await row('service_role')).toBe(true);
			expect(await row('anon')).toBe(false);
			expect(await row('authenticated')).toBe(false);
		}
	});

	it('enforces check constraints', async () => {
		await expect(db.query(`insert into public.tenants (user_id, status, source) values ($1, 'weird', 'invite')`, [U1])).rejects.toThrow();
		await expect(db.query(`insert into public.device_codes (device_code_hash, user_code_hash, client_name, status, expires_at) values ('d','u','c','nope', now())`)).rejects.toThrow();
	});

	it('redeem_invite: ok, one tenant per user, exhausted, expired, invalid', async () => {
		await db.exec(`
			insert into public.invites (code_hash, created_by, max_uses) values ('one', '${U1}', 1);
			insert into public.invites (code_hash, created_by, max_uses, expires_at) values ('old', '${U1}', 5, now() - interval '1 minute');
			insert into public.invites (code_hash, created_by, max_uses) values ('spare', '${U1}', 5);
		`);
		const call = async (user: string, code: string) => (await q<{ r: { result: string; tenant?: Record<string, unknown> } }>(`select public.redeem_invite($1, $2) as r`, [user, code]))[0].r;

		expect(await call(U1, 'nope')).toEqual({ result: 'invalid' });
		expect(await call(U1, 'old')).toEqual({ result: 'expired' });
		const ok = await call(U1, 'one');
		expect(ok.result).toBe('ok');
		expect(ok.tenant).toMatchObject({ user_id: U1, status: 'active', source: 'invite', endpoint: null });
		expect(await call(U2, 'one')).toEqual({ result: 'exhausted' });
		// same user again: refused without burning a use
		expect(await call(U1, 'spare')).toEqual({ result: 'already_has_tenant' });
		expect((await q<{ uses: number }>(`select uses from public.invites where code_hash = 'spare'`))[0].uses).toBe(0);
		expect((await q<{ uses: number }>(`select uses from public.invites where code_hash = 'one'`))[0].uses).toBe(1);
		expect((await q(`select 1 from public.tenants`)).length).toBe(1);
	});

	it('rate_limit_hit counts within a window', async () => {
		const hit = async (k: string, w: string) => (await q<{ n: number }>(`select public.rate_limit_hit($1, $2::timestamptz) as n`, [k, w]))[0].n;
		expect(await hit('k', '2026-01-01T00:00:00Z')).toBe(1);
		expect(await hit('k', '2026-01-01T00:00:00Z')).toBe(2);
		expect(await hit('k', '2026-01-01T01:00:00Z')).toBe(1);
		expect(await hit('other', '2026-01-01T00:00:00Z')).toBe(1);
	});

	it('deleting the auth user cascades to devices, tenants and device codes', async () => {
		await db.exec(`
			insert into public.devices (user_id, name, refresh_hash) values ('${U1}', 'd', 'h1');
			insert into public.device_codes (device_code_hash, user_code_hash, client_name, status, user_id, expires_at) values ('dc','uc','c','approved','${U1}', now());
		`);
		await db.exec(`delete from auth.users where id = '${U1}'`);
		expect(await q(`select 1 from public.devices`)).toEqual([]);
		expect(await q(`select 1 from public.tenants where user_id = '${U1}'`)).toEqual([]);
		expect(await q(`select 1 from public.device_codes`)).toEqual([]);
	});
});
