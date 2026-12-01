import { describe, expect, it } from 'vitest';
import { MemoryStore } from './memory-store';
import { createDeviceCode, decideDeviceCode, findPendingByUserCode, normalizeUserCode, pollDeviceCode, USER_CODE_ALPHABET } from '../src/lib/server/device';
import { sha256Hex } from '../src/lib/server/crypto';

const origin = 'https://xenosynthesis.com';

describe('device flow (A6)', () => {
	it('issues codes with the specified shape', async () => {
		const s = new MemoryStore();
		const c = await createDeviceCode(s, 'golem on host', origin, 1000);
		expect(c.user_code).toMatch(/^[BCDFGHJKLMNPQRSTVWXZ]{4}-[BCDFGHJKLMNPQRSTVWXZ]{4}$/);
		expect([...c.user_code.replace('-', '')].every((ch) => USER_CODE_ALPHABET.includes(ch))).toBe(true);
		expect(c.device_code.length).toBeGreaterThanOrEqual(43); // 256 bits base64url
		expect(c.expires_in).toBe(600);
		expect(c.interval).toBe(5);
		expect(c.verification_uri).toBe(`${origin}/device`);
		expect(c.verification_uri_complete).toBe(`${origin}/device?code=${c.user_code}`);
	});

	it('stores only hashes', async () => {
		const s = new MemoryStore();
		const c = await createDeviceCode(s, 'x', origin, 1000);
		const row = [...s.codes.values()][0];
		expect(row.device_code_hash).toBe(await sha256Hex(c.device_code));
		expect(JSON.stringify(row)).not.toContain(c.device_code);
		expect(JSON.stringify(row)).not.toContain(c.user_code.replace('-', ''));
	});

	it('pending, then approved mints a device exactly once', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const c = await createDeviceCode(s, 'golem on box', origin, 1000);
		expect(await pollDeviceCode(s, c.device_code, 1000)).toEqual({ ok: false, error: 'authorization_pending' });
		expect(await decideDeviceCode(s, c.user_code.toLowerCase(), u.id, true, 1002)).toBe(true);
		const r = await pollDeviceCode(s, c.device_code, 1010);
		expect(r.ok).toBe(true);
		if (!r.ok) return;
		expect(r.refresh_token.length).toBeGreaterThanOrEqual(43);
		const dev = s.devices.get(r.device_id)!;
		expect(dev.user_id).toBe(u.id);
		expect(dev.name).toBe('golem on box');
		expect(dev.refresh_hash).toBe(await sha256Hex(r.refresh_token));
		// the code is consumed
		expect(await pollDeviceCode(s, c.device_code, 1020)).toEqual({ ok: false, error: 'expired_token' });
		expect(s.devices.size).toBe(1);
	});

	it('concurrent polls of an approved code mint one device', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const c = await createDeviceCode(s, 'x', origin, 1000);
		await decideDeviceCode(s, c.user_code, u.id, true, 1001);
		const results = await Promise.all([pollDeviceCode(s, c.device_code, 1010), pollDeviceCode(s, c.device_code, 1010)]);
		expect(results.filter((r) => r.ok)).toHaveLength(1);
		expect(s.devices.size).toBe(1);
	});

	it('denied reports access_denied', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const c = await createDeviceCode(s, 'x', origin, 1000);
		await decideDeviceCode(s, c.user_code, u.id, false, 1001);
		expect(await pollDeviceCode(s, c.device_code, 1010)).toEqual({ ok: false, error: 'access_denied' });
		expect(s.devices.size).toBe(0);
	});

	it('polling faster than the interval gets slow_down', async () => {
		const s = new MemoryStore();
		const c = await createDeviceCode(s, 'x', origin, 1000);
		expect(await pollDeviceCode(s, c.device_code, 1000)).toMatchObject({ error: 'authorization_pending' });
		expect(await pollDeviceCode(s, c.device_code, 1001)).toMatchObject({ error: 'slow_down' });
		expect(await pollDeviceCode(s, c.device_code, 1002)).toMatchObject({ error: 'slow_down' });
		// a well-behaved client resumes at the interval
		expect(await pollDeviceCode(s, c.device_code, 1007)).toMatchObject({ error: 'authorization_pending' });
		expect(await pollDeviceCode(s, c.device_code, 1012)).toMatchObject({ error: 'authorization_pending' });
	});

	it('expires after 600 seconds, and an expired code cannot be approved', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const c = await createDeviceCode(s, 'x', origin, 1000);
		expect(await decideDeviceCode(s, c.user_code, u.id, true, 1600)).toBe(false);
		expect(await findPendingByUserCode(s, c.user_code, 1600)).toBeNull();
		expect(await pollDeviceCode(s, c.device_code, 1600)).toEqual({ ok: false, error: 'expired_token' });
		expect(s.codes.size).toBe(0);
	});

	it('unknown device codes read as expired_token', async () => {
		expect(await pollDeviceCode(new MemoryStore(), 'x'.repeat(43), 1000)).toEqual({ ok: false, error: 'expired_token' });
	});

	it('lookup does not change state (approval is never a GET)', async () => {
		const s = new MemoryStore();
		const c = await createDeviceCode(s, 'golem on box', origin, 1000);
		const found = await findPendingByUserCode(s, c.user_code, 1001);
		expect(found).toMatchObject({ client_name: 'golem on box', user_code: c.user_code });
		expect([...s.codes.values()][0].status).toBe('pending');
	});

	it('a code cannot be decided twice', async () => {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const c = await createDeviceCode(s, 'x', origin, 1000);
		expect(await decideDeviceCode(s, c.user_code, u.id, false, 1001)).toBe(true);
		expect(await decideDeviceCode(s, c.user_code, u.id, true, 1002)).toBe(false);
	});

	it('normalizes user codes and rejects bad ones', () => {
		expect(normalizeUserCode('bcdf-ghjk')).toBe('BCDFGHJK');
		expect(normalizeUserCode('BCDFGHJA')).toBeNull(); // A is not in the alphabet
		expect(normalizeUserCode('BCDF')).toBeNull();
	});

	it('cleans the client name', async () => {
		const s = new MemoryStore();
		await createDeviceCode(s, 'evil\u0000\nname' + 'x'.repeat(200), origin, 1000);
		const name = [...s.codes.values()][0].client_name;
		expect(name.length).toBeLessThanOrEqual(80);
		expect(name).not.toMatch(/[\u0000-\u001f]/);
	});
});

describe('device revoke', () => {
	it('revokes only the owner\'s device, once', async () => {
		const { approvedDevice } = await import('./memory-store');
		const s = new MemoryStore();
		const a = s.addUser('a@example.com');
		const b = s.addUser('b@example.com');
		const d = await approvedDevice(s, a.id);
		expect(await s.revokeDevice(b.id, d.device_id, 2000)).toBe(false);
		expect(await s.listDevices(a.id)).toHaveLength(1);
		expect(await s.revokeDevice(a.id, d.device_id, 2000)).toBe(true);
		expect(await s.revokeDevice(a.id, d.device_id, 2001)).toBe(false);
		expect(await s.listDevices(a.id)).toHaveLength(0);
	});
});
