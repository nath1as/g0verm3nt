import { redirect } from '@sveltejs/kit';
import type { RequestHandler } from './$types';
import { finishOAuth } from '$lib/server/authflow';
import { takeNext } from '$lib/server/web';

export const GET: RequestHandler = async (event) => {
	const next = takeNext(event.cookies);
	const ok = event.locals.auth ? await finishOAuth(event.locals.auth, event.url.searchParams.get('code')) : false;
	redirect(303, ok ? next : '/signin?error=oauth');
};
