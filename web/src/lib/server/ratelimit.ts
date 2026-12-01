import type { Store } from './store/types';

/**
 * Fixed-window counter. Returns true if the action is allowed.
 * Denied attempts still count, so a hammering client stays denied for the window.
 */
export async function rateLimit(store: Store, key: string, limit: number, windowSecs: number, nowSecs: number): Promise<boolean> {
	const windowStart = nowSecs - (nowSecs % windowSecs);
	return (await store.hitRateLimit(key, windowStart)) <= limit;
}
