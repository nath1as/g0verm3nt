import type { DeviceCodeRow, DeviceRow, InviteRow, RedeemOutcome, Store, Tenant, UserSummary } from '../src/lib/server/store/types';

/** In-memory Store for tests. Mirrors the semantics of the Supabase store and its SQL functions. */
export class MemoryStore implements Store {
	users = new Map<string, UserSummary>();
	devices = new Map<string, DeviceRow>();
	codes = new Map<string, DeviceCodeRow>();
	invites = new Map<string, InviteRow>();
	tenants = new Map<string, Tenant>();
	deletions = new Map<string, { tenant_id: string; requested_at: number; completed_at: number | null }>();
	limits = new Map<string, number>();
	keepAlives = 0;
	private seq = 0;

	addUser(email: string, id = `00000000-0000-4000-8000-${String(++this.seq).padStart(12, '0')}`): UserSummary {
		const u = { id, email, created_at: 1000 };
		this.users.set(id, u);
		return u;
	}

	async insertDeviceCode(r: Pick<DeviceCodeRow, 'device_code_hash' | 'user_code_hash' | 'client_name' | 'created_at' | 'expires_at'>) {
		if (this.codes.has(r.device_code_hash) || [...this.codes.values()].some((c) => c.user_code_hash === r.user_code_hash)) return false;
		this.codes.set(r.device_code_hash, { ...r, status: 'pending', user_id: null, last_polled_at: null });
		return true;
	}
	async getDeviceCode(h: string) {
		const c = this.codes.get(h);
		return c ? { ...c } : null;
	}
	async getPendingDeviceCodeByUserHash(h: string, now: number) {
		const c = [...this.codes.values()].find((x) => x.user_code_hash === h && x.status === 'pending' && x.expires_at > now);
		return c ? { ...c } : null;
	}
	async decideDeviceCode(h: string, userId: string, approve: boolean, now: number) {
		const c = [...this.codes.values()].find((x) => x.user_code_hash === h && x.status === 'pending' && x.expires_at > now);
		if (!c) return false;
		c.status = approve ? 'approved' : 'denied';
		c.user_id = userId;
		return true;
	}
	async setDeviceCodePolled(h: string, now: number) {
		const c = this.codes.get(h);
		if (c) c.last_polled_at = now;
	}
	async takeApprovedDeviceCode(h: string) {
		const c = this.codes.get(h);
		if (!c || c.status !== 'approved') return null;
		this.codes.delete(h);
		return c;
	}
	async deleteDeviceCode(h: string) {
		this.codes.delete(h);
	}

	async insertDevice(r: DeviceRow) {
		if ([...this.devices.values()].some((d) => d.refresh_hash === r.refresh_hash)) throw new Error('duplicate refresh_hash');
		this.devices.set(r.id, { ...r });
	}
	async getDeviceByRefreshHash(h: string) {
		const d = [...this.devices.values()].find((x) => x.refresh_hash === h);
		return d ? { ...d } : null;
	}
	async setDeviceLastUsed(id: string, now: number) {
		const d = this.devices.get(id);
		if (d) d.last_used_at = now;
	}
	async listDevices(userId: string) {
		return [...this.devices.values()].filter((d) => d.user_id === userId && d.revoked_at === null).sort((a, b) => b.created_at - a.created_at);
	}
	async revokeDevice(userId: string, id: string, now: number) {
		const d = this.devices.get(id);
		if (!d || d.user_id !== userId || d.revoked_at !== null) return false;
		d.revoked_at = now;
		return true;
	}

	async getTenantByUser(userId: string) {
		const t = [...this.tenants.values()].find((x) => x.user_id === userId);
		return t ? { ...t } : null;
	}
	async listTenants() {
		return [...this.tenants.values()];
	}
	async listUsers(limit: number) {
		return [...this.users.values()].slice(0, limit);
	}

	async insertInvite(r: InviteRow) {
		this.invites.set(r.code_hash, { ...r });
	}
	async listInvites(limit: number) {
		return [...this.invites.values()].slice(0, limit);
	}
	/** No await between the check and the writes, so it is atomic like the SQL function. */
	async redeemInvite(userId: string, codeHash: string, now: number): Promise<{ outcome: RedeemOutcome; tenant?: Tenant }> {
		if ([...this.tenants.values()].some((t) => t.user_id === userId)) return { outcome: 'already_has_tenant' };
		const inv = this.invites.get(codeHash);
		if (!inv) return { outcome: 'invalid' };
		if (inv.expires_at !== null && inv.expires_at <= now) return { outcome: 'expired' };
		if (inv.uses >= inv.max_uses) return { outcome: 'exhausted' };
		inv.uses += 1;
		const tenant: Tenant = { id: crypto.randomUUID(), user_id: userId, status: 'active', source: 'invite', endpoint: null, created_at: now };
		this.tenants.set(tenant.id, tenant);
		return { outcome: 'ok', tenant: { ...tenant } };
	}

	async hitRateLimit(key: string, windowStart: number) {
		const k = `${key}|${windowStart}`;
		const n = (this.limits.get(k) ?? 0) + 1;
		this.limits.set(k, n);
		return n;
	}

	async deleteAccount(userId: string, now: number) {
		const t = [...this.tenants.values()].find((x) => x.user_id === userId);
		if (t) this.deletions.set(t.id, { tenant_id: t.id, requested_at: now, completed_at: null });
		for (const d of this.devices.values()) if (d.user_id === userId && d.revoked_at === null) d.revoked_at = now;
		// cascade from auth.users
		for (const [id, d] of this.devices) if (d.user_id === userId) this.devices.delete(id);
		for (const [id, c] of this.codes) if (c.user_id === userId) this.codes.delete(id);
		for (const [id, x] of this.tenants) if (x.user_id === userId) this.tenants.delete(id);
		this.users.delete(userId);
	}

	async keepAlive() {
		this.keepAlives++;
	}
}

export async function approvedDevice(store: MemoryStore, userId: string) {
	const { createDeviceCode, decideDeviceCode, pollDeviceCode } = await import('../src/lib/server/device');
	const c = await createDeviceCode(store, 'golem on test', 'https://example.test', 1000);
	await decideDeviceCode(store, c.user_code, userId, true, 1001);
	const r = await pollDeviceCode(store, c.device_code, 1002);
	if (!r.ok) throw new Error('setup failed');
	return r;
}
