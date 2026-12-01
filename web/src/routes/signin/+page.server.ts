import { fail, redirect } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import { requestEmailLink, startOAuth } from '$lib/server/authflow';
import { rememberNext, safeNext } from '$lib/server/web';

export const load: PageServerLoad = async ({ locals, url }) => {
	const next = safeNext(url.searchParams.get('next'));
	const configured = !!locals.auth;
	if (configured && (await locals.getUser())) redirect(303, next);
	return {
		configured,
		next,
		siteKey: locals.config.PUBLIC_TURNSTILE_SITE_KEY ?? null,
		error: url.searchParams.get('error')
	};
};

export const actions: Actions = {
	email: async ({ request, locals, cookies, url }) => {
		if (!locals.auth) return fail(503, { message: 'not_configured' });
		const form = await request.formData();
		const email = String(form.get('email') ?? '');
		const captcha = form.get('cf-turnstile-response');
		const result = await requestEmailLink(locals.auth, email, typeof captcha === 'string' && captcha ? captcha : undefined);
		if (result === 'sent') {
			rememberNext(cookies, url, String(form.get('next') ?? ''));
			// Same outcome whether or not the address has an account.
			return { sent: true };
		}
		const messages = {
			invalid_email: 'Enter a valid email address.',
			rate_limited: 'Too many requests. Wait a while and try again.',
			captcha: 'The bot check failed. Reload the page and try again.',
			failed: 'We could not send the link. Try again later.'
		} as const;
		return fail(result === 'rate_limited' ? 429 : 400, { message: messages[result] });
	},
	oauth: async ({ request, locals, cookies, url }) => {
		if (!locals.auth) return fail(503, { message: 'not_configured' });
		const form = await request.formData();
		const target = await startOAuth(locals.auth, String(form.get('provider') ?? ''), url.origin);
		if (!target) return fail(400, { message: 'Could not start that sign-in. Try again or use the email link.' });
		rememberNext(cookies, url, String(form.get('next') ?? ''));
		redirect(303, target);
	}
};
