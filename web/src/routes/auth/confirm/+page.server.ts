import { fail, redirect } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import { confirmEmail } from '$lib/server/authflow';
import { takeNext } from '$lib/server/web';

/**
 * A4: the GET only renders a button. Mail scanners that open the link must not use up the token,
 * so nothing here touches Supabase. The token is consumed by the POST below.
 */
export const load: PageServerLoad = async ({ url }) => {
	const tokenHash = url.searchParams.get('token_hash');
	const type = url.searchParams.get('type');
	return { tokenHash: tokenHash && type === 'email' ? tokenHash : null, type };
};

export const actions: Actions = {
	default: async ({ request, locals, cookies }) => {
		if (!locals.auth) return fail(503, { message: 'Sign-in is not configured on this server.' });
		const form = await request.formData();
		const ok = await confirmEmail(locals.auth, String(form.get('token_hash') ?? ''), String(form.get('type') ?? ''));
		if (!ok) return fail(400, { message: 'That link did not work. It may have expired or already been used.' });
		redirect(303, takeNext(cookies));
	}
};
