import { json } from '@sveltejs/kit';
import type { RequestHandler } from './$types';
import { getStore } from '$lib/server/context';
import { now } from '$lib/server/crypto';
import { rateLimit } from '$lib/server/ratelimit';
import { redeemInvite } from '$lib/server/tenant';

export const POST: RequestHandler = async (event) => {
	const store = getStore(event);
	const headers = { 'cache-control': 'no-store' };
	const user = await event.locals.getUser();
	if (!user) return json({ error: 'unauthenticated' }, { status: 401, headers });
	let code = '';
	try {
		if ((event.request.headers.get('content-type') ?? '').includes('application/json')) {
			code = String(((await event.request.json()) as { code?: unknown }).code ?? '');
		} else {
			code = String((await event.request.formData()).get('code') ?? '');
		}
	} catch {
		/* empty code */
	}
	const nowSecs = now();
	if (!(await rateLimit(store, `invite:user:${user.id}`, 10, 3600, nowSecs))) {
		return json({ error: 'rate_limited' }, { status: 429, headers });
	}
	const r = await redeemInvite(store, user.id, code, nowSecs);
	if (r.ok) return json({ tenant: { id: r.tenant.id, status: r.tenant.status, endpoint: r.tenant.endpoint } }, { headers });
	return json({ error: r.reason }, { status: r.reason === 'already_has_tenant' ? 409 : 400, headers });
};
