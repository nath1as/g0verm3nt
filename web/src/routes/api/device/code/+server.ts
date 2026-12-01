import { json } from '@sveltejs/kit';
import type { RequestHandler } from './$types';
import { clientIp, getStore } from '$lib/server/context';
import { createDeviceCode } from '$lib/server/device';
import { now } from '$lib/server/crypto';
import { rateLimit } from '$lib/server/ratelimit';

const headers = { 'cache-control': 'no-store' };

export const POST: RequestHandler = async (event) => {
	const store = getStore(event);
	const nowSecs = now();
	// A6: 10 code requests per IP per hour.
	if (!(await rateLimit(store, `device:ip:${clientIp(event)}`, 10, 3600, nowSecs))) {
		return json({ error: 'rate_limited' }, { status: 429, headers });
	}
	let name: unknown;
	try {
		name = ((await event.request.json()) as { client_name?: unknown }).client_name;
	} catch {
		name = undefined;
	}
	return json(await createDeviceCode(store, name, event.url.origin, nowSecs), { headers });
};
