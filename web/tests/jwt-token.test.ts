import { beforeAll, describe, expect, it } from 'vitest';
import { MemoryStore, approvedDevice } from './memory-store';
import { jwks, signAccessToken, verifyAccessToken, type JwtConfig } from '../src/lib/server/jwt';
import { issueAccessToken, parseBearer } from '../src/lib/server/tokenapi';
import { b64urlDecode } from '../src/lib/server/crypto';

let cfg: JwtConfig;

beforeAll(async () => {
	const kp = (await crypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify'])) as CryptoKeyPair;
	const jwk = await crypto.subtle.exportKey('jwk', kp.privateKey);
	cfg = { privateJwk: JSON.stringify(jwk), kid: 'test-kid', issuer: 'https://xenosynthesis.com', audience: 'agd-gateway' };
});

const expectIssAud = { iss: 'https://xenosynthesis.com', aud: 'agd-gateway' };
const parts = (t: string) => t.split('.');
const json = (s: string) => JSON.parse(new TextDecoder().decode(b64urlDecode(s)));

describe('JWT (A7)', () => {
	it('signs a token that verifies against the JWKS with the specified claims and header', async () => {
		const t = await signAccessToken(cfg, { tenantId: 'tenant-1', userId: 'user-1', deviceId: 'dev-1' }, 5000);
		expect(json(parts(t)[0])).toEqual({ alg: 'EdDSA', typ: 'JWT', kid: 'test-kid' });
		const claims = await verifyAccessToken(t, jwks(cfg) as never, expectIssAud, 5001);
		expect(claims).toMatchObject({ iss: 'https://xenosynthesis.com', aud: 'agd-gateway', sub: 'tenant-1', uid: 'user-1', did: 'dev-1', iat: 5000, exp: 5300 });
		expect(claims!.jti.length).toBeGreaterThanOrEqual(16);
	});

	it('gives each token a distinct jti', async () => {
		const a = json(parts(await signAccessToken(cfg, { tenantId: 't', userId: 'u', deviceId: 'd' }, 1))[1]);
		const b = json(parts(await signAccessToken(cfg, { tenantId: 't', userId: 'u', deviceId: 'd' }, 1))[1]);
		expect(a.jti).not.toBe(b.jti);
	});

	it('the JWKS contains only the public key', () => {
		const doc = jwks(cfg) as { keys: Record<string, string>[] };
		expect(doc.keys).toHaveLength(1);
		expect(doc.keys[0]).toMatchObject({ kty: 'OKP', crv: 'Ed25519', alg: 'EdDSA', use: 'sig', kid: 'test-kid' });
		expect(doc.keys[0].d).toBeUndefined();
	});

	it('rejects tampering, wrong key, wrong iss/aud, and expiry beyond 30 s leeway', async () => {
		const t = await signAccessToken(cfg, { tenantId: 't', userId: 'u', deviceId: 'd' }, 5000);
		const doc = jwks(cfg) as never;
		const [h, p, s] = parts(t);
		const forgedPayload = btoa(JSON.stringify({ ...json(p), sub: 'other' })).replace(/=+$/, '').replace(/\+/g, '-').replace(/\//g, '_');
		expect(await verifyAccessToken(`${h}.${forgedPayload}.${s}`, doc, expectIssAud, 5001)).toBeNull();

		const other = (await crypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify'])) as CryptoKeyPair;
		const otherCfg = { ...cfg, privateJwk: JSON.stringify(await crypto.subtle.exportKey('jwk', other.privateKey)) };
		const forged = await signAccessToken(otherCfg, { tenantId: 't', userId: 'u', deviceId: 'd' }, 5000);
		expect(await verifyAccessToken(forged, doc, expectIssAud, 5001)).toBeNull();

		expect(await verifyAccessToken(t, doc, { ...expectIssAud, aud: 'other' }, 5001)).toBeNull();
		expect(await verifyAccessToken(t, doc, { ...expectIssAud, iss: 'https://evil.example' }, 5001)).toBeNull();
		expect(await verifyAccessToken(t, doc, expectIssAud, 5300 + 30)).not.toBeNull();
		expect(await verifyAccessToken(t, doc, expectIssAud, 5300 + 31)).toBeNull();
	});

	it('rejects a non-Ed25519 key in config', async () => {
		await expect(signAccessToken({ ...cfg, privateJwk: '{"kty":"RSA"}' }, { tenantId: 't', userId: 'u', deviceId: 'd' })).rejects.toThrow();
	});
});

describe('POST /api/token logic (A7 table)', () => {
	async function setup() {
		const s = new MemoryStore();
		const u = s.addUser('a@example.com');
		const d = await approvedDevice(s, u.id);
		return { s, u, d };
	}
	const grant = (s: MemoryStore, userId: string, patch: Partial<{ status: 'active' | 'suspended'; endpoint: string | null }> = {}) => {
		s.tenants.set('t1', { id: 't1', user_id: userId, status: 'active', source: 'invite', endpoint: null, created_at: 1, ...patch });
	};

	it('401 invalid_token: no header, unknown token', async () => {
		const { s } = await setup();
		expect(await issueAccessToken(s, null, cfg)).toEqual({ status: 401, body: { error: 'invalid_token' } });
		expect(await issueAccessToken(s, 'nope', cfg)).toEqual({ status: 401, body: { error: 'invalid_token' } });
	});

	it('401 invalid_token: revoked device', async () => {
		const { s, u, d } = await setup();
		grant(s, u.id, { endpoint: 'wss://n1.example/ws' });
		await s.revokeDevice(u.id, d.device_id, 2000);
		expect(await issueAccessToken(s, d.refresh_token, cfg)).toEqual({ status: 401, body: { error: 'invalid_token' } });
	});

	it('403 no_tenant', async () => {
		const { s, d } = await setup();
		expect(await issueAccessToken(s, d.refresh_token, cfg)).toEqual({ status: 403, body: { error: 'no_tenant' } });
	});

	it('403 tenant_suspended', async () => {
		const { s, u, d } = await setup();
		grant(s, u.id, { status: 'suspended', endpoint: 'wss://n1.example/ws' });
		expect(await issueAccessToken(s, d.refresh_token, cfg)).toEqual({ status: 403, body: { error: 'tenant_suspended' } });
	});

	it('503 hosting_unavailable: tenant without endpoint (null or empty)', async () => {
		const { s, u, d } = await setup();
		grant(s, u.id, { endpoint: null });
		expect(await issueAccessToken(s, d.refresh_token, cfg)).toEqual({ status: 503, body: { error: 'hosting_unavailable' } });
		grant(s, u.id, { endpoint: '' });
		expect(await issueAccessToken(s, d.refresh_token, cfg)).toEqual({ status: 503, body: { error: 'hosting_unavailable' } });
	});

	it('200 with a verifiable token, expires_in 300 and the endpoint', async () => {
		const { s, u, d } = await setup();
		grant(s, u.id, { endpoint: 'wss://n1.example/ws' });
		const r = await issueAccessToken(s, d.refresh_token, cfg, 9000);
		expect(r.status).toBe(200);
		if (r.status !== 200) return;
		expect(r.body.expires_in).toBe(300);
		expect(r.body.endpoint).toBe('wss://n1.example/ws');
		const claims = await verifyAccessToken(r.body.access_token, jwks(cfg) as never, expectIssAud, 9001);
		expect(claims).toMatchObject({ sub: 't1', uid: u.id, did: d.device_id, iat: 9000, exp: 9300 });
		expect(s.devices.get(d.device_id)!.last_used_at).toBe(9000);
	});

	it('parses the Bearer header', () => {
		expect(parseBearer('Bearer abc')).toBe('abc');
		expect(parseBearer('bearer abc')).toBe('abc');
		expect(parseBearer('Basic abc')).toBeNull();
		expect(parseBearer(null)).toBeNull();
	});
});
