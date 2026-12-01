import { error } from '@sveltejs/kit';
import type { RequestEvent } from '@sveltejs/kit';
import type { Store } from './store/types';
import type { AppConfig } from './env';
import type { JwtConfig } from './jwt';

export function getStore(event: RequestEvent): Store {
	if (!event.locals.store) error(503, 'This server is not configured yet (no database).');
	return event.locals.store;
}

export function clientIp(event: RequestEvent): string {
	try {
		return event.getClientAddress();
	} catch {
		return 'unknown';
	}
}

export function jwtConfig(cfg: AppConfig): JwtConfig | null {
	if (!cfg.JWT_PRIVATE_JWK || !cfg.JWT_KID) return null;
	return {
		privateJwk: cfg.JWT_PRIVATE_JWK,
		kid: cfg.JWT_KID,
		issuer: cfg.JWT_ISSUER || 'https://xenosynthesis.com',
		audience: cfg.JWT_AUDIENCE || 'agd-gateway'
	};
}
