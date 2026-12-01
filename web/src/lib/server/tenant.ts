import type { Store, Tenant } from './store/types';
import { now, randomFromAlphabet, sha256Hex } from './crypto';

export const INVITE_ALPHABET = 'ABCDEFGHJKLMNPQRSTUVWXYZ23456789';

export function normalizeInviteCode(input: string): string {
	return input.toUpperCase().replace(/[\s-]/g, '');
}

export function formatInviteCode(c: string): string {
	return c.match(/.{1,4}/g)!.join('-');
}

/** Returns the plaintext code once; only its hash is stored. */
export async function createInvite(store: Store, createdBy: string, maxUses: number, expiresAt: number | null, nowSecs = now()): Promise<string> {
	const code = randomFromAlphabet(INVITE_ALPHABET, 16);
	await store.insertInvite({ code_hash: await sha256Hex(code), created_by: createdBy, max_uses: maxUses, uses: 0, expires_at: expiresAt, created_at: nowSecs });
	return formatInviteCode(code);
}

export type RedeemResult =
	| { ok: true; tenant: Tenant }
	| { ok: false; reason: 'already_has_tenant' | 'invalid' | 'exhausted' | 'expired' };

/** A8: redeeming a valid code creates the user's one tenant (active, source invite, no endpoint). */
export async function redeemInvite(store: Store, userId: string, codeInput: string, nowSecs = now()): Promise<RedeemResult> {
	const normalized = normalizeInviteCode(codeInput);
	if (normalized.length !== 16) return { ok: false, reason: 'invalid' };
	const r = await store.redeemInvite(userId, await sha256Hex(normalized), nowSecs);
	if (r.outcome === 'ok' && r.tenant) return { ok: true, tenant: r.tenant };
	return { ok: false, reason: r.outcome === 'ok' ? 'invalid' : r.outcome };
}
