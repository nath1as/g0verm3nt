// WebCrypto helpers: random tokens, hashing, constant-time compare, base64url.

const enc = new TextEncoder();

export function bytesToHex(b: Uint8Array): string {
	let s = '';
	for (const x of b) s += x.toString(16).padStart(2, '0');
	return s;
}

export function b64url(b: Uint8Array | ArrayBuffer): string {
	const u = b instanceof Uint8Array ? b : new Uint8Array(b);
	let s = '';
	for (const x of u) s += String.fromCharCode(x);
	return btoa(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

export function b64urlDecode(s: string): Uint8Array<ArrayBuffer> {
	const p = s.replace(/-/g, '+').replace(/_/g, '/') + '==='.slice((s.length + 3) % 4);
	const bin = atob(p);
	const out = new Uint8Array(new ArrayBuffer(bin.length));
	for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
	return out;
}

export function randomBytes(n: number): Uint8Array {
	return crypto.getRandomValues(new Uint8Array(n));
}

/** 256-bit random token, base64url. */
export function newToken(): string {
	return b64url(randomBytes(32));
}

/** Random UUID (v4, 122 random bits). Ids are uuid columns in Postgres. */
export function newId(): string {
	return crypto.randomUUID();
}

/** Pick `len` characters uniformly from `alphabet` (rejection sampling, no modulo bias). */
export function randomFromAlphabet(alphabet: string, len: number): string {
	const n = alphabet.length;
	const limit = 256 - (256 % n);
	let out = '';
	while (out.length < len) {
		for (const b of randomBytes(len * 2)) {
			if (b < limit && out.length < len) out += alphabet[b % n];
		}
	}
	return out;
}

export async function sha256Hex(input: string): Promise<string> {
	return bytesToHex(new Uint8Array(await crypto.subtle.digest('SHA-256', enc.encode(input))));
}

/** Constant-time string comparison (length difference leaks, content does not). */
export function timingSafeEqual(a: string, b: string): boolean {
	const x = enc.encode(a);
	const y = enc.encode(b);
	let diff = x.length ^ y.length;
	const n = Math.max(x.length, y.length);
	for (let i = 0; i < n; i++) diff |= (x[i] ?? 0) ^ (y[i] ?? 0);
	return diff === 0;
}

export function now(): number {
	return Math.floor(Date.now() / 1000);
}
