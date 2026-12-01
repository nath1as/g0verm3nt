import { error, fail } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import { isAdminUser, requireUser } from '$lib/server/authflow';
import { getStore } from '$lib/server/context';
import { now } from '$lib/server/crypto';
import { createInvite } from '$lib/server/tenant';

async function adminOnly(event: Parameters<PageServerLoad>[0]) {
	const user = requireUser(await event.locals.getUser(), event.url);
	// 404 rather than 403: do not advertise the page to non-admins.
	if (!isAdminUser(user)) error(404, 'Not found');
	return user;
}

export const load: PageServerLoad = async (event) => {
	await adminOnly(event);
	const store = getStore(event);
	const [users, tenants, invites] = await Promise.all([store.listUsers(200), store.listTenants(), store.listInvites(100)]);
	const byUser = new Map(tenants.map((t) => [t.user_id, t]));
	return {
		users: users.map((u) => ({
			id: u.id,
			email: u.email,
			created_at: u.created_at,
			tenant: byUser.get(u.id)?.status ?? null
		})),
		tenants: tenants.map((t) => ({ id: t.id, user_id: t.user_id, status: t.status, source: t.source, endpoint: t.endpoint, created_at: t.created_at })),
		invites: invites.map((i) => ({ ref: i.code_hash.slice(0, 8), uses: i.uses, max_uses: i.max_uses, expires_at: i.expires_at, created_at: i.created_at }))
	};
};

export const actions: Actions = {
	invite: async (event) => {
		const user = await adminOnly(event as unknown as Parameters<PageServerLoad>[0]);
		const form = await event.request.formData();
		const maxUses = Number.parseInt(String(form.get('max_uses') ?? '1'), 10);
		const days = Number.parseInt(String(form.get('days') ?? '0'), 10);
		if (!Number.isInteger(maxUses) || maxUses < 1 || maxUses > 1000) return fail(400, { message: 'Max uses must be 1 to 1000.' });
		if (!Number.isInteger(days) || days < 0 || days > 365) return fail(400, { message: 'Days must be 0 to 365 (0 for no expiry).' });
		const nowSecs = now();
		const code = await createInvite(getStore(event), user.id, maxUses, days > 0 ? nowSecs + days * 86400 : null, nowSecs);
		return { code };
	}
};
