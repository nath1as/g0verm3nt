import type { Handle } from '@sveltejs/kit';
import { dev } from '$app/environment';
import { loadConfig } from '$lib/server/config';
import { isAdmin } from '$lib/server/env';
import { createAuthClient, createStore } from '$lib/server/supabase';
import type { SessionUser } from '$lib/server/authflow';
import { ORIGIN_EXEMPT, originAllowed } from '$lib/server/web';

const SAFE_METHODS = new Set(['GET', 'HEAD', 'OPTIONS']);

export const handle: Handle = async ({ event, resolve }) => {
	const config = loadConfig(event.platform?.env);
	event.locals.config = config;
	event.locals.store = createStore(config);
	event.locals.auth = createAuthClient(config, event.cookies, event.url);

	// A3: Origin must match for state-changing requests (on top of SvelteKit's form check).
	if (
		!SAFE_METHODS.has(event.request.method) &&
		!ORIGIN_EXEMPT.includes(event.url.pathname) &&
		!originAllowed(event.request.headers.get('origin'), event.url.origin)
	) {
		return new Response('Cross-origin request refused', { status: 403, headers: { 'cache-control': 'no-store' } });
	}

	let cached: Promise<SessionUser | null> | undefined;
	event.locals.getUser = () => {
		cached ??= (async () => {
			if (!event.locals.auth) return null;
			// getUser() validates the token with Supabase Auth; it also refreshes and rewrites cookies.
			const { data, error } = await event.locals.auth.getUser();
			if (error || !data.user?.email) return null;
			return { id: data.user.id, email: data.user.email, isAdmin: isAdmin(config, data.user.email) };
		})();
		return cached;
	};

	const response = await resolve(event);
	const h = response.headers;
	h.set('X-Content-Type-Options', 'nosniff');
	h.set('Referrer-Policy', 'strict-origin-when-cross-origin');
	h.set('X-Frame-Options', 'DENY');
	h.set('Permissions-Policy', 'camera=(), microphone=(), geolocation=()');
	h.set('Cross-Origin-Opener-Policy', 'same-origin');
	if (!dev) h.set('Strict-Transport-Security', 'max-age=31536000');
	if (!h.has('cache-control')) h.set('cache-control', 'private, no-store');
	return response;
};
