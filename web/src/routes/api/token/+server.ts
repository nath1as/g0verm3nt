import { json } from '@sveltejs/kit';
import type { RequestHandler } from './$types';
import { getStore, jwtConfig } from '$lib/server/context';
import { issueAccessToken, parseBearer } from '$lib/server/tokenapi';

export const POST: RequestHandler = async (event) => {
	const store = getStore(event);
	const r = await issueAccessToken(store, parseBearer(event.request.headers.get('authorization')), jwtConfig(event.locals.config));
	return json(r.body, { status: r.status, headers: { 'cache-control': 'no-store' } });
};
