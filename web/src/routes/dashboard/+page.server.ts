import { fail, redirect } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import { requireUser } from '$lib/server/authflow';
import { getStore } from '$lib/server/context';
import { now } from '$lib/server/crypto';
import { rateLimit } from '$lib/server/ratelimit';
import { redeemInvite } from '$lib/server/tenant';

const redeemMessages = {
	already_has_tenant: 'You already have a hosted slot.',
	invalid: 'That code is not valid.',
	exhausted: 'That code has been used up.',
	expired: 'That code has expired.'
} as const;

export const load: PageServerLoad = async (event) => {
	const user = requireUser(await event.locals.getUser(), event.url);
	const store = getStore(event);
	const [tenant, devices] = await Promise.all([store.getTenantByUser(user.id), store.listDevices(user.id)]);
	return {
		user: { email: user.email, isAdmin: user.isAdmin },
		tenant: tenant && { status: tenant.status, source: tenant.source, hasEndpoint: !!tenant.endpoint, created_at: tenant.created_at },
		devices: devices.map((d) => ({ id: d.id, name: d.name, created_at: d.created_at, last_used_at: d.last_used_at }))
	};
};

export const actions: Actions = {
	redeem: async (event) => {
		const user = requireUser(await event.locals.getUser(), event.url);
		const store = getStore(event);
		const code = String((await event.request.formData()).get('code') ?? '');
		const nowSecs = now();
		if (!(await rateLimit(store, `invite:user:${user.id}`, 10, 3600, nowSecs))) {
			return fail(429, { redeem: 'Too many tries. Wait a while and try again.' });
		}
		const r = await redeemInvite(store, user.id, code, nowSecs);
		if (!r.ok) return fail(400, { redeem: redeemMessages[r.reason] });
		return { redeemed: true };
	},
	revoke: async (event) => {
		const user = requireUser(await event.locals.getUser(), event.url);
		const id = String((await event.request.formData()).get('device_id') ?? '');
		if (!/^[0-9a-f-]{36}$/.test(id)) return fail(400, { revoke: 'Unknown device.' });
		const ok = await getStore(event).revokeDevice(user.id, id, now());
		return ok ? { revoked: true } : fail(404, { revoke: 'Unknown device.' });
	},
	signout: async (event) => {
		await event.locals.auth?.signOut({ scope: 'local' });
		redirect(303, '/');
	},
	delete: async (event) => {
		const user = requireUser(await event.locals.getUser(), event.url);
		const confirm = String((await event.request.formData()).get('confirm') ?? '').trim().toLowerCase();
		if (confirm !== user.email.toLowerCase()) {
			return fail(400, { delete: 'Type your email address exactly to confirm.' });
		}
		await getStore(event).deleteAccount(user.id, now());
		await event.locals.auth?.signOut({ scope: 'local' }).catch(() => undefined);
		redirect(303, '/?deleted=1');
	}
};
