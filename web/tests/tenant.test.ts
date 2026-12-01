import { describe, expect, it } from 'vitest';
import { MemoryStore, approvedDevice } from './memory-store';
import { createInvite, redeemInvite } from '../src/lib/server/tenant';
import { sha256Hex } from '../src/lib/server/crypto';
import { issueAccessToken } from '../src/lib/server/tokenapi';
import { isAdmin } from '../src/lib/server/env';
import { isAdminUser, requireUser } from '../src/lib/server/authflow';

describe('invites (A8)', () => {
	it('creates a 16 character code, stored hashed', async () => {
		const s = new MemoryStore();
		const code = await createInvite(s, 'admin', 1, null, 1000);
		expect(code).toMatch(/^[A-Z2-9]{4}(-[A-Z2-9]{4}){3}$/);
		const stored = [...s.invites.keys()][0];
		expect(stored).toBe(await sha256Hex(code.replaceAll('-', '')));
		expect(JSON.stringify([...s.invites.values()])).not.toContain(code.replaceAll('-', ''));
	});

	it('redeem creates an active, invite-sourced tenant with no endpoint', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const code = await createInvite(s, 'admin', 1, null, 1000);
		const r = await redeemInvite(s, u.id, code.toLowerCase(), 1001);
		expect(r.ok).toBe(true);
		if (!r.ok) return;
		expect(r.tenant).toMatchObject({ user_id: u.id, status: 'active', source: 'invite', endpoint: null });
		expect([...s.invites.values()][0].uses).toBe(1);
	});

	it('refuses an exhausted code', async () => {
		const s = new MemoryStore();
		const a = s.addUser('a@example.com');
		const b = s.addUser('b@example.com');
		const code = await createInvite(s, 'admin', 1, null, 1000);
		expect((await redeemInvite(s, a.id, code, 1001)).ok).toBe(true);
		expect(await redeemInvite(s, b.id, code, 1002)).toEqual({ ok: false, reason: 'exhausted' });
		expect(s.tenants.size).toBe(1);
	});

	it('refuses an expired code and does not consume it', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const code = await createInvite(s, 'admin', 5, 2000, 1000);
		expect(await redeemInvite(s, u.id, code, 2000)).toEqual({ ok: false, reason: 'expired' });
		expect([...s.invites.values()][0].uses).toBe(0);
		expect((await redeemInvite(s, u.id, code, 1999)).ok).toBe(true);
	});

	it('refuses unknown and malformed codes', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		expect(await redeemInvite(s, u.id, 'AAAA-AAAA-AAAA-AAAA', 1)).toEqual({ ok: false, reason: 'invalid' });
		expect(await redeemInvite(s, u.id, 'short', 1)).toEqual({ ok: false, reason: 'invalid' });
	});

	it('one tenant per user, and the second redeem does not burn a use', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const c1 = await createInvite(s, 'admin', 1, null, 1000);
		const c2 = await createInvite(s, 'admin', 1, null, 1000);
		expect((await redeemInvite(s, u.id, c1, 1001)).ok).toBe(true);
		expect(await redeemInvite(s, u.id, c2, 1002)).toEqual({ ok: false, reason: 'already_has_tenant' });
		expect([...s.invites.values()].map((i) => i.uses).sort()).toEqual([0, 1]);
	});

	it('two concurrent redeems of a one-use code: exactly one wins', async () => {
		const s = new MemoryStore();
		const a = s.addUser('a@example.com');
		const b = s.addUser('b@example.com');
		const code = await createInvite(s, 'admin', 1, null, 1000);
		const [x, y] = await Promise.all([redeemInvite(s, a.id, code, 1001), redeemInvite(s, b.id, code, 1001)]);
		expect([x.ok, y.ok].filter(Boolean)).toHaveLength(1);
		expect(s.tenants.size).toBe(1);
		expect([...s.invites.values()][0].uses).toBe(1);
	});
});

describe('account deletion (A8)', () => {
	it('writes tenant_deletions, revokes devices and removes the user rows', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const other = s.addUser('b@example.com');
		const d = await approvedDevice(s, u.id);
		await approvedDevice(s, other.id);
		const code = await createInvite(s, 'admin', 1, null, 1000);
		const r = await redeemInvite(s, u.id, code, 1001);
		if (!r.ok) throw new Error('setup');

		await s.deleteAccount(u.id, 5000);

		expect(s.deletions.get(r.tenant.id)).toEqual({ tenant_id: r.tenant.id, requested_at: 5000, completed_at: null });
		expect(s.users.has(u.id)).toBe(false);
		expect(s.tenants.size).toBe(0);
		expect([...s.devices.values()].every((x) => x.user_id !== u.id)).toBe(true);
		expect(s.users.has(other.id)).toBe(true);
		expect(s.devices.size).toBe(1);
		// the old refresh token no longer works
		expect(await issueAccessToken(s, d.refresh_token, null, 5001)).toEqual({ status: 401, body: { error: 'invalid_token' } });
	});

	it('writes no deletion row for a user without a tenant', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		await s.deleteAccount(u.id, 5000);
		expect(s.deletions.size).toBe(0);
	});
});

describe('admin gate', () => {
	it('matches ADMIN_EMAILS case-insensitively and exactly', () => {
		const cfg = { ADMIN_EMAILS: ' Boss@Example.com , second@example.com ' };
		expect(isAdmin(cfg, 'boss@example.com')).toBe(true);
		expect(isAdmin(cfg, 'SECOND@example.com')).toBe(true);
		expect(isAdmin(cfg, 'boss@example.com.evil.test')).toBe(false);
		expect(isAdmin(cfg, 'x@example.com')).toBe(false);
		expect(isAdmin({}, 'boss@example.com')).toBe(false);
		expect(isAdmin(cfg, undefined)).toBe(false);
	});

	it('isAdminUser is false for anonymous and non-admin users', () => {
		expect(isAdminUser(null)).toBe(false);
		expect(isAdminUser({ id: '1', email: 'a@b.c', isAdmin: false })).toBe(false);
		expect(isAdminUser({ id: '1', email: 'a@b.c', isAdmin: true })).toBe(true);
	});

	it('requireUser redirects anonymous visitors to /signin with a return path', () => {
		const url = new URL('https://x.test/admin?a=1');
		try {
			requireUser(null, url);
			expect.unreachable();
		} catch (e) {
			expect(e).toMatchObject({ status: 303, location: '/signin?next=%2Fadmin%3Fa%3D1' });
		}
	});
});
