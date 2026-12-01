// Ed25519 (EdDSA) access tokens via WebCrypto. Runs on Workers and Node 20+.
import { b64url, b64urlDecode, newToken, now } from './crypto';

export const ACCESS_TTL = 300;

export interface AccessClaims {
	iss: string;
	aud: string;
	sub: string;
	uid: string;
	did: string;
	iat: number;
	exp: number;
	jti: string;
}

export interface JwtConfig {
	privateJwk: string; // JSON string
	kid: string;
	issuer: string;
	audience: string;
}

const enc = new TextEncoder();

function parsePrivate(json: string): JsonWebKey {
	const jwk = JSON.parse(json) as JsonWebKey;
	if (jwk.kty !== 'OKP' || jwk.crv !== 'Ed25519' || !jwk.d || !jwk.x) throw new Error('JWT_PRIVATE_JWK must be an Ed25519 private JWK');
	return jwk;
}

export function publicJwk(cfg: Pick<JwtConfig, 'privateJwk' | 'kid'>): JsonWebKey & { kid: string } {
	const k = parsePrivate(cfg.privateJwk);
	return { kty: 'OKP', crv: 'Ed25519', x: k.x, alg: 'EdDSA', use: 'sig', kid: cfg.kid };
}

export function jwks(cfg: Pick<JwtConfig, 'privateJwk' | 'kid'>): { keys: unknown[] } {
	return { keys: [publicJwk(cfg)] };
}

export async function signAccessToken(
	cfg: JwtConfig,
	p: { tenantId: string; userId: string; deviceId: string },
	nowSecs = now()
): Promise<string> {
	const key = await crypto.subtle.importKey('jwk', parsePrivate(cfg.privateJwk), { name: 'Ed25519' }, false, ['sign']);
	const header = { alg: 'EdDSA', typ: 'JWT', kid: cfg.kid };
	const claims: AccessClaims = {
		iss: cfg.issuer,
		aud: cfg.audience,
		sub: p.tenantId,
		uid: p.userId,
		did: p.deviceId,
		iat: nowSecs,
		exp: nowSecs + ACCESS_TTL,
		jti: newToken().slice(0, 22)
	};
	const input = `${b64url(enc.encode(JSON.stringify(header)))}.${b64url(enc.encode(JSON.stringify(claims)))}`;
	const sig = await crypto.subtle.sign({ name: 'Ed25519' }, key, enc.encode(input));
	return `${input}.${b64url(sig)}`;
}

/** Reference verifier (what the gateway does). Used in tests; not on a request path here. */
export async function verifyAccessToken(
	token: string,
	jwksDoc: { keys: (JsonWebKey & { kid?: string })[] },
	expect: { iss: string; aud: string },
	nowSecs = now(),
	leeway = 30
): Promise<AccessClaims | null> {
	const parts = token.split('.');
	if (parts.length !== 3) return null;
	try {
		const header = JSON.parse(new TextDecoder().decode(b64urlDecode(parts[0])));
		if (header.alg !== 'EdDSA') return null;
		const jwk = jwksDoc.keys.find((k) => k.kid === header.kid);
		if (!jwk) return null;
		const key = await crypto.subtle.importKey('jwk', jwk, { name: 'Ed25519' }, false, ['verify']);
		const ok = await crypto.subtle.verify({ name: 'Ed25519' }, key, b64urlDecode(parts[2]), enc.encode(`${parts[0]}.${parts[1]}`));
		if (!ok) return null;
		const c = JSON.parse(new TextDecoder().decode(b64urlDecode(parts[1]))) as AccessClaims;
		if (c.iss !== expect.iss || c.aud !== expect.aud) return null;
		if (c.exp + leeway < nowSecs) return null;
		return c;
	} catch {
		return null;
	}
}
