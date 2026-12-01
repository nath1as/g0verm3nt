import type { SupabaseClient } from '@supabase/supabase-js';
import type { DeviceCodeRow, DeviceRow, InviteRow, RedeemOutcome, Store, Tenant, UserSummary } from './types';

const iso = (s: number) => new Date(s * 1000).toISOString();
const iso0 = (s: number | null) => (s === null ? null : iso(s));
const sec = (t: string | null) => (t === null ? null : Math.floor(new Date(t).getTime() / 1000));

type Res<T> = { data: T | null; error: { message: string; code?: string } | null };

function check<T>(r: Res<T>): T | null {
	if (r.error) throw new Error(`database error: ${r.error.message}`);
	return r.data;
}

/** Rows of a list query, never null. */
function rowsOf<T>(r: Res<T[]>): T[] {
	return check(r) ?? [];
}

/* eslint-disable @typescript-eslint/no-explicit-any */
const toDevice = (r: any): DeviceRow => ({
	id: r.id,
	user_id: r.user_id,
	name: r.name,
	refresh_hash: r.refresh_hash,
	created_at: sec(r.created_at)!,
	last_used_at: sec(r.last_used_at),
	revoked_at: sec(r.revoked_at)
});
const toCode = (r: any): DeviceCodeRow => ({
	device_code_hash: r.device_code_hash,
	user_code_hash: r.user_code_hash,
	client_name: r.client_name,
	status: r.status,
	user_id: r.user_id,
	created_at: sec(r.created_at)!,
	expires_at: sec(r.expires_at)!,
	last_polled_at: sec(r.last_polled_at)
});
const toTenant = (r: any): Tenant => ({
	id: r.id,
	user_id: r.user_id,
	status: r.status,
	source: r.source,
	endpoint: r.endpoint,
	created_at: sec(r.created_at)!
});
const toInvite = (r: any): InviteRow => ({
	code_hash: r.code_hash,
	created_by: r.created_by,
	max_uses: r.max_uses,
	uses: r.uses,
	expires_at: sec(r.expires_at),
	created_at: sec(r.created_at)!
});

/** Store over Supabase Postgres. Must be given a client built with the service-role key. */
export class SupabaseStore implements Store {
	constructor(private db: SupabaseClient) {}

	async insertDeviceCode(row: Pick<DeviceCodeRow, 'device_code_hash' | 'user_code_hash' | 'client_name' | 'created_at' | 'expires_at'>) {
		const { error } = await this.db.from('device_codes').insert({
			device_code_hash: row.device_code_hash,
			user_code_hash: row.user_code_hash,
			client_name: row.client_name,
			status: 'pending',
			created_at: iso(row.created_at),
			expires_at: iso(row.expires_at)
		});
		if (error) {
			if (error.code === '23505') return false;
			throw new Error(`database error: ${error.message}`);
		}
		return true;
	}

	async getDeviceCode(h: string) {
		const d = check(await this.db.from('device_codes').select('*').eq('device_code_hash', h).maybeSingle());
		return d ? toCode(d) : null;
	}

	async getPendingDeviceCodeByUserHash(h: string, now: number) {
		const d = check(
			await this.db.from('device_codes').select('*').eq('user_code_hash', h).eq('status', 'pending').gt('expires_at', iso(now)).maybeSingle()
		);
		return d ? toCode(d) : null;
	}

	async decideDeviceCode(h: string, userId: string, approve: boolean, now: number) {
		const rows = rowsOf(
			await this.db
				.from('device_codes')
				.update({ status: approve ? 'approved' : 'denied', user_id: userId })
				.eq('user_code_hash', h)
				.eq('status', 'pending')
				.gt('expires_at', iso(now))
				.select('device_code_hash')
		);
		return rows.length > 0;
	}

	async setDeviceCodePolled(h: string, now: number) {
		check(await this.db.from('device_codes').update({ last_polled_at: iso(now) }).eq('device_code_hash', h));
	}

	async takeApprovedDeviceCode(h: string) {
		const rows = rowsOf(await this.db.from('device_codes').delete().eq('device_code_hash', h).eq('status', 'approved').select('*'));
		return rows.length ? toCode(rows[0]) : null;
	}

	async deleteDeviceCode(h: string) {
		check(await this.db.from('device_codes').delete().eq('device_code_hash', h));
	}

	async insertDevice(r: DeviceRow) {
		check(
			await this.db.from('devices').insert({
				id: r.id,
				user_id: r.user_id,
				name: r.name,
				refresh_hash: r.refresh_hash,
				created_at: iso(r.created_at)
			})
		);
	}

	async getDeviceByRefreshHash(h: string) {
		const d = check(await this.db.from('devices').select('*').eq('refresh_hash', h).maybeSingle());
		return d ? toDevice(d) : null;
	}

	async setDeviceLastUsed(id: string, now: number) {
		check(await this.db.from('devices').update({ last_used_at: iso(now) }).eq('id', id));
	}

	async listDevices(userId: string) {
		const rows = rowsOf(await this.db.from('devices').select('*').eq('user_id', userId).is('revoked_at', null).order('created_at', { ascending: false }));
		return rows.map(toDevice);
	}

	async revokeDevice(userId: string, deviceId: string, now: number) {
		const rows = rowsOf(
			await this.db.from('devices').update({ revoked_at: iso(now) }).eq('id', deviceId).eq('user_id', userId).is('revoked_at', null).select('id')
		);
		return rows.length > 0;
	}

	async getTenantByUser(userId: string) {
		const d = check(await this.db.from('tenants').select('*').eq('user_id', userId).maybeSingle());
		return d ? toTenant(d) : null;
	}

	async listTenants() {
		return rowsOf(await this.db.from('tenants').select('*').order('created_at', { ascending: false }).limit(500)).map(toTenant);
	}

	async listUsers(limit: number): Promise<UserSummary[]> {
		const { data, error } = await this.db.auth.admin.listUsers({ page: 1, perPage: limit });
		if (error) throw new Error(`auth admin error: ${error.message}`);
		return data.users.map((u) => ({ id: u.id, email: u.email ?? '', created_at: sec(u.created_at)! }));
	}

	async insertInvite(r: InviteRow) {
		check(
			await this.db.from('invites').insert({
				code_hash: r.code_hash,
				created_by: r.created_by,
				max_uses: r.max_uses,
				uses: 0,
				expires_at: iso0(r.expires_at),
				created_at: iso(r.created_at)
			})
		);
	}

	async listInvites(limit: number) {
		return rowsOf(await this.db.from('invites').select('*').order('created_at', { ascending: false }).limit(limit)).map(toInvite);
	}

	async redeemInvite(userId: string, codeHash: string, _now: number): Promise<{ outcome: RedeemOutcome; tenant?: Tenant }> {
		const r = check(await this.db.rpc("redeem_invite", { p_user_id: userId, p_code_hash: codeHash })) as unknown as {
			result: RedeemOutcome;
			tenant?: unknown;
		};
		return { outcome: r.result, tenant: r.tenant ? toTenant(r.tenant) : undefined };
	}

	async hitRateLimit(key: string, windowStart: number) {
		return check(await this.db.rpc('rate_limit_hit', { p_key: key, p_window_start: iso(windowStart) })) as number;
	}

	async deleteAccount(userId: string, now: number) {
		const tenant = await this.getTenantByUser(userId);
		if (tenant) {
			// Written first so the hosting side hears about it even if the user delete fails midway.
			check(await this.db.from('tenant_deletions').upsert({ tenant_id: tenant.id, requested_at: iso(now) }, { onConflict: 'tenant_id', ignoreDuplicates: true }));
		}
		check(await this.db.from('devices').update({ revoked_at: iso(now) }).eq('user_id', userId).is('revoked_at', null));
		const { error } = await this.db.auth.admin.deleteUser(userId); // cascades to our rows
		if (error) throw new Error(`auth admin error: ${error.message}`);
	}

	async keepAlive(now: number) {
		check(await this.db.from('rate_limits').select('key').limit(1));
		check(await this.db.from('rate_limits').delete().lt('window_start', iso(now - 86400)));
		check(await this.db.from('device_codes').delete().lt('expires_at', iso(now - 3600)));
	}
}
