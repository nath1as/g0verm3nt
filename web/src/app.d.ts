import type { AppConfig } from '$lib/server/env';
import type { AuthClient, SessionUser } from '$lib/server/authflow';
import type { Store } from '$lib/server/store/types';

declare global {
	namespace App {
		interface Platform {
			env: Record<string, unknown>;
			ctx: ExecutionContext;
		}
		interface Locals {
			config: AppConfig;
			store: Store | null;
			/** Null when Supabase Auth is not configured. */
			auth: AuthClient | null;
			/** Validated with Supabase Auth (getUser), memoized per request. Never the raw session. */
			getUser: () => Promise<SessionUser | null>;
		}
		interface Error {
			message: string;
		}
	}
}

export {};
