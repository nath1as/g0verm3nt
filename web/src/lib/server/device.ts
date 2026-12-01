import type { Store } from './store/types';
import { newId, newToken, now, randomFromAlphabet, sha256Hex } from './crypto';

export const USER_CODE_ALPHABET = 'BCDFGHJKLMNPQRSTVWXZ';
export const DEVICE_CODE_TTL = 600;
export const POLL_INTERVAL = 5;
/** Polls closer together than this (whole-second clocks, so one second of slack) get slow_down. */
const MIN_POLL_GAP = POLL_INTERVAL - 1;

export function formatUserCode(c: string): string {
	return `${c.slice(0, 4)}-${c.slice(4)}`;
}

/** Uppercase, strip separators. Returns null if it cannot be a user code. */
export function normalizeUserCode(input: string): string | null {
	const c = input.toUpperCase().replace(/[\s-]/g, '');
	return c.length === 8 && [...c].every((ch) => USER_CODE_ALPHABET.includes(ch)) ? c : null;
}

export function cleanClientName(raw: unknown): string {
	const s = typeof raw === 'string' ? raw : '';
	// eslint-disable-next-line no-control-regex
	const cleaned = s.replace(/[\u0000-\u001f\u007f]/g, ' ').trim().slice(0, 80);
	return cleaned || 'golem';
}

export async function createDeviceCode(store: Store, clientName: unknown, origin: string, nowSecs = now()) {
	const name = cleanClientName(clientName);
	const deviceCode = newToken();
	for (let attempt = 0; attempt < 5; attempt++) {
		const userCode = randomFromAlphabet(USER_CODE_ALPHABET, 8);
		const ok = await store.insertDeviceCode({
			device_code_hash: await sha256Hex(deviceCode),
			user_code_hash: await sha256Hex(userCode),
			client_name: name,
			created_at: nowSecs,
			expires_at: nowSecs + DEVICE_CODE_TTL
		});
		if (!ok) continue; // user_code collision, try another
		const shown = formatUserCode(userCode);
		const complete = new URL('/device', origin);
		complete.searchParams.set('code', shown);
		return {
			device_code: deviceCode,
			user_code: shown,
			verification_uri: new URL('/device', origin).toString(),
			verification_uri_complete: complete.toString(),
			expires_in: DEVICE_CODE_TTL,
			interval: POLL_INTERVAL
		};
	}
	throw new Error('could not allocate a user code');
}

/** Look up a pending, unexpired code by what the user typed. */
export async function findPendingByUserCode(store: Store, input: string, nowSecs = now()) {
	const code = normalizeUserCode(input);
	if (!code) return null;
	const row = await store.getPendingDeviceCodeByUserHash(await sha256Hex(code), nowSecs);
	return row ? { client_name: row.client_name, expires_at: row.expires_at, user_code: formatUserCode(code) } : null;
}

/** Approve or deny. Only a pending, unexpired code changes state. Returns whether it did. */
export async function decideDeviceCode(store: Store, userCodeInput: string, userId: string, approve: boolean, nowSecs = now()) {
	const code = normalizeUserCode(userCodeInput);
	if (!code) return false;
	return store.decideDeviceCode(await sha256Hex(code), userId, approve, nowSecs);
}

export type PollResult =
	| { ok: true; refresh_token: string; device_id: string }
	| { ok: false; error: 'authorization_pending' | 'slow_down' | 'access_denied' | 'expired_token' };

export async function pollDeviceCode(store: Store, deviceCode: string, nowSecs = now()): Promise<PollResult> {
	const hash = await sha256Hex(deviceCode);
	const row = await store.getDeviceCode(hash);
	if (!row) return { ok: false, error: 'expired_token' };
	if (row.expires_at <= nowSecs) {
		await store.deleteDeviceCode(hash);
		return { ok: false, error: 'expired_token' };
	}
	if (row.status === 'denied') {
		await store.deleteDeviceCode(hash);
		return { ok: false, error: 'access_denied' };
	}
	if (row.status === 'approved' && row.user_id) {
		// Claim the row so concurrent polls cannot both mint a device.
		const claimed = await store.takeApprovedDeviceCode(hash);
		if (!claimed || !claimed.user_id) return { ok: false, error: 'expired_token' };
		const refresh = newToken();
		const deviceId = newId();
		await store.insertDevice({
			id: deviceId,
			user_id: claimed.user_id,
			name: claimed.client_name,
			refresh_hash: await sha256Hex(refresh),
			created_at: nowSecs,
			last_used_at: null,
			revoked_at: null
		});
		return { ok: true, refresh_token: refresh, device_id: deviceId };
	}
	const tooFast = row.last_polled_at !== null && nowSecs - row.last_polled_at < MIN_POLL_GAP;
	await store.setDeviceCodePolled(hash, nowSecs);
	return { ok: false, error: tooFast ? 'slow_down' : 'authorization_pending' };
}
