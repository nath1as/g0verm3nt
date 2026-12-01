import { createClient } from '@supabase/supabase-js';
import { createServerClient } from '@supabase/ssr';
import type { Cookies } from '@sveltejs/kit';
import type { AppConfig } from './env';
import type { AuthClient } from './authflow';
import { SupabaseStore } from './store/supabase';
import type { Store } from './store/types';
import { cookieSecure } from './web';

/** Service-role store (bypasses RLS). Null when Supabase is not configured. */
export function createStore(cfg: AppConfig): Store | null {
	if (!cfg.PUBLIC_SUPABASE_URL || !cfg.SUPABASE_SERVICE_ROLE_KEY) return null;
	const client = createClient(cfg.PUBLIC_SUPABASE_URL, cfg.SUPABASE_SERVICE_ROLE_KEY, {
		auth: { persistSession: false, autoRefreshToken: false, detectSessionInUrl: false }
	});
	return new SupabaseStore(client);
}

/** Per-request auth client (anon key) whose session cookies are read and written on the server. PKCE flow. */
export function createAuthClient(cfg: AppConfig, cookies: Cookies, url: URL): AuthClient | null {
	if (!cfg.PUBLIC_SUPABASE_URL || !cfg.PUBLIC_SUPABASE_ANON_KEY) return null;
	const client = createServerClient(cfg.PUBLIC_SUPABASE_URL, cfg.PUBLIC_SUPABASE_ANON_KEY, {
		auth: { flowType: 'pkce' },
		cookies: {
			getAll: () => cookies.getAll(),
			setAll: (list) => {
				for (const { name, value, options } of list) {
					cookies.set(name, value, { ...options, path: '/', httpOnly: true, secure: cookieSecure(url), sameSite: 'lax' });
				}
			}
		}
	});
	return client.auth as unknown as AuthClient;
}
