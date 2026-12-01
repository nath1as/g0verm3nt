/** Every configuration variable the server reads. All optional so the site runs unconfigured. */
export interface AppConfig {
	PUBLIC_SUPABASE_URL?: string;
	PUBLIC_SUPABASE_ANON_KEY?: string;
	SUPABASE_SERVICE_ROLE_KEY?: string;
	PUBLIC_TURNSTILE_SITE_KEY?: string;
	JWT_PRIVATE_JWK?: string;
	JWT_KID?: string;
	JWT_ISSUER?: string;
	JWT_AUDIENCE?: string;
	ADMIN_EMAILS?: string;
}

export function isAdmin(cfg: Pick<AppConfig, 'ADMIN_EMAILS'>, email: string | undefined | null): boolean {
	if (!email) return false;
	const list = (cfg.ADMIN_EMAILS ?? '')
		.split(',')
		.map((s) => s.trim().toLowerCase())
		.filter(Boolean);
	return list.includes(email.toLowerCase());
}
