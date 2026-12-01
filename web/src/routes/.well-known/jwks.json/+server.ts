import { json } from '@sveltejs/kit';
import type { RequestHandler } from './$types';
import { jwtConfig } from '$lib/server/context';
import { jwks } from '$lib/server/jwt';

export const GET: RequestHandler = async (event) => {
	const cfg = jwtConfig(event.locals.config);
	if (!cfg) return json({ keys: [] }, { headers: { 'cache-control': 'no-store' } });
	return json(jwks(cfg), { headers: { 'cache-control': 'public, max-age=300' } });
};
