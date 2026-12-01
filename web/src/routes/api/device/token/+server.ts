import { json } from '@sveltejs/kit';
import type { RequestHandler } from './$types';
import { getStore } from '$lib/server/context';
import { pollDeviceCode } from '$lib/server/device';

export const POST: RequestHandler = async (event) => {
	const store = getStore(event);
	let code: unknown;
	try {
		code = ((await event.request.json()) as { device_code?: unknown }).device_code;
	} catch {
		code = undefined;
	}
	const headers = { 'cache-control': 'no-store' };
	if (typeof code !== 'string' || code.length < 20 || code.length > 100) {
		return json({ error: 'expired_token' }, { status: 400, headers });
	}
	const r = await pollDeviceCode(store, code);
	if (r.ok) return json({ refresh_token: r.refresh_token, device_id: r.device_id }, { headers });
	return json({ error: r.error }, { status: 400, headers });
};
