// Server-only: reads secrets. Lives under $lib/server so SvelteKit refuses to bundle it for the browser.
import { env as privateEnv } from '$env/dynamic/private';
import { env as publicEnv } from '$env/dynamic/public';
import type { AppConfig } from './env';

/**
 * Merge order: build/runtime env first, then the Worker's bindings (platform.env, which also carries
 * .dev.vars under `vite dev` and `wrangler dev`).
 */
export function loadConfig(platformEnv: Record<string, unknown> | undefined): AppConfig {
	const merged: Record<string, unknown> = { ...publicEnv, ...privateEnv, ...(platformEnv ?? {}) };
	const pick = (k: keyof AppConfig) => {
		const v = merged[k];
		if (typeof v !== 'string' || v.trim() === '') return undefined;
		// wrangler.jsonc ships placeholders for the owner to fill in; they count as "not configured".
		if (/REPLACE-WITH|YOUR-PROJECT-REF/.test(v)) return undefined;
		return v.trim();
	};
	return {
		PUBLIC_SUPABASE_URL: pick('PUBLIC_SUPABASE_URL'),
		PUBLIC_SUPABASE_ANON_KEY: pick('PUBLIC_SUPABASE_ANON_KEY'),
		SUPABASE_SERVICE_ROLE_KEY: pick('SUPABASE_SERVICE_ROLE_KEY'),
		PUBLIC_TURNSTILE_SITE_KEY: pick('PUBLIC_TURNSTILE_SITE_KEY'),
		JWT_PRIVATE_JWK: pick('JWT_PRIVATE_JWK'),
		JWT_KID: pick('JWT_KID'),
		JWT_ISSUER: pick('JWT_ISSUER'),
		JWT_AUDIENCE: pick('JWT_AUDIENCE'),
		ADMIN_EMAILS: pick('ADMIN_EMAILS')
	};
}
