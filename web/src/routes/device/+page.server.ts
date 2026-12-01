import { fail } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import { requireUser } from '$lib/server/authflow';
import { getStore } from '$lib/server/context';
import { now } from '$lib/server/crypto';
import { decideDeviceCode, findPendingByUserCode } from '$lib/server/device';
import { rateLimit } from '$lib/server/ratelimit';

export const load: PageServerLoad = async (event) => {
	const user = requireUser(await event.locals.getUser(), event.url);
	const store = getStore(event);
	const code = event.url.searchParams.get('code');
	if (!code) return { code: null, pending: null, tried: false };
	const nowSecs = now();
	if (!(await rateLimit(store, `device:lookup:${user.id}`, 30, 3600, nowSecs))) {
		return { code, pending: null, tried: true, limited: true };
	}
	// A GET only looks the code up. Approval is a POST.
	const pending = await findPendingByUserCode(store, code, nowSecs);
	return { code, pending, tried: true, limited: false };
};

export const actions: Actions = {
	default: async (event) => {
		const user = requireUser(await event.locals.getUser(), event.url);
		const store = getStore(event);
		const form = await event.request.formData();
		const decision = form.get('decision');
		if (decision !== 'approve' && decision !== 'deny') return fail(400, { message: 'Choose Approve or Deny.' });
		const ok = await decideDeviceCode(store, String(form.get('code') ?? ''), user.id, decision === 'approve');
		if (!ok) return fail(400, { message: 'That code is not valid any more. Run golem login again.' });
		return { decided: decision };
	}
};
