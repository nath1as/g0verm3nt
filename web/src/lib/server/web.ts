// Request-level helpers shared by routes and hooks.
import type { Cookies } from '@sveltejs/kit';

/** Only same-site relative paths. Anything else becomes /dashboard. */
export function safeNext(next: string | null | undefined): string {
	// eslint-disable-next-line no-control-regex
	if (!next || !next.startsWith('/') || next.startsWith('//') || next.startsWith('/\\') || /[\u0000-\u001f]/.test(next)) {
		return '/dashboard';
	}
	return next;
}

/** Secure everywhere except plain-http localhost (browsers differ on Secure cookies there; Safari rejects them). */
export function cookieSecure(url: URL): boolean {
	return !(url.protocol === 'http:' && (url.hostname === 'localhost' || url.hostname === '127.0.0.1'));
}

const NEXT_COOKIE = 'xs_next';

/** Remember where to go after sign-in. The email link cannot carry it, so it rides in a cookie. */
export function rememberNext(cookies: Cookies, url: URL, next: string) {
	cookies.set(NEXT_COOKIE, safeNext(next), { path: '/', httpOnly: true, secure: cookieSecure(url), sameSite: 'lax', maxAge: 3600 });
}

export function takeNext(cookies: Cookies): string {
	const n = safeNext(cookies.get(NEXT_COOKIE));
	cookies.delete(NEXT_COOKIE, { path: '/' });
	return n;
}

/** A3: state-changing requests must carry an Origin that matches the site. */
export function originAllowed(requestOrigin: string | null, siteOrigin: string): boolean {
	return requestOrigin !== null && requestOrigin === siteOrigin;
}

/** Golem endpoints use bearer tokens or device codes, not cookies, and send no Origin. */
export const ORIGIN_EXEMPT = ['/api/device/code', '/api/device/token', '/api/token'];
