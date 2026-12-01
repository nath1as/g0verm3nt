import type { Store } from './store/types';
import { now, sha256Hex } from './crypto';
import { signAccessToken, ACCESS_TTL, type JwtConfig } from './jwt';

export type TokenResult =
	| { status: 200; body: { access_token: string; expires_in: number; endpoint: string } }
	| { status: 401 | 403 | 503; body: { error: string } };

export function parseBearer(header: string | null): string | null {
	const m = header?.match(/^Bearer\s+(\S+)$/i);
	return m ? m[1] : null;
}

/** POST /api/token logic (A7). */
export async function issueAccessToken(
	store: Store,
	refreshToken: string | null,
	cfg: JwtConfig | null,
	nowSecs = now()
): Promise<TokenResult> {
	if (!refreshToken) return { status: 401, body: { error: 'invalid_token' } };
	const device = await store.getDeviceByRefreshHash(await sha256Hex(refreshToken));
	if (!device || device.revoked_at !== null) return { status: 401, body: { error: 'invalid_token' } };
	const tenant = await store.getTenantByUser(device.user_id);
	if (!tenant) return { status: 403, body: { error: 'no_tenant' } };
	if (tenant.status !== 'active') return { status: 403, body: { error: 'tenant_suspended' } };
	if (!tenant.endpoint) return { status: 503, body: { error: 'hosting_unavailable' } };
	if (!cfg) return { status: 503, body: { error: 'hosting_unavailable' } };
	// Limit writes: record last use at most hourly.
	if (device.last_used_at === null || nowSecs - device.last_used_at >= 3600) {
		await store.setDeviceLastUsed(device.id, nowSecs);
	}
	const access_token = await signAccessToken(cfg, { tenantId: tenant.id, userId: device.user_id, deviceId: device.id }, nowSecs);
	return { status: 200, body: { access_token, expires_in: ACCESS_TTL, endpoint: tenant.endpoint } };
}
