// Separate tiny Worker with a daily cron (spec A10). The SvelteKit adapter owns the main Worker's entry
// and exposes only `fetch`, so the scheduled trigger lives here. It runs one trivial query so a free
// Supabase project is not paused for inactivity, plus cheap housekeeping.
import { createClient } from '@supabase/supabase-js';
import { SupabaseStore } from '../src/lib/server/store/supabase';

interface Env {
	PUBLIC_SUPABASE_URL: string;
	SUPABASE_SERVICE_ROLE_KEY: string;
}

export default {
	async scheduled(_controller, env, ctx) {
		const db = createClient(env.PUBLIC_SUPABASE_URL, env.SUPABASE_SERVICE_ROLE_KEY, {
			auth: { persistSession: false, autoRefreshToken: false }
		});
		ctx.waitUntil(new SupabaseStore(db).keepAlive(Math.floor(Date.now() / 1000)));
	}
} satisfies ExportedHandler<Env>;
