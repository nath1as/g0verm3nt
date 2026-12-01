// Server logic around Supabase Auth. Thin wrappers over an AuthClient so they can be tested with a mock.
import { redirect } from '@sveltejs/kit';

interface AuthErr {
	status?: number;
	message: string;
}

export interface AuthClient {
	signInWithOtp(a: { email: string; options?: { shouldCreateUser?: boolean; captchaToken?: string } }): Promise<{ error: AuthErr | null }>;
	signInWithOAuth(a: {
		provider: 'google' | 'github';
		options: { redirectTo: string; skipBrowserRedirect: boolean };
	}): Promise<{ data: { url: string | null }; error: AuthErr | null }>;
	verifyOtp(a: { token_hash: string; type: 'email' }): Promise<{ error: AuthErr | null }>;
	exchangeCodeForSession(code: string): Promise<{ error: AuthErr | null }>;
	getUser(): Promise<{ data: { user: { id: string; email?: string } | null }; error: AuthErr | null }>;
	signOut(a?: { scope?: 'global' | 'local' | 'others' }): Promise<{ error: AuthErr | null }>;
}

export function isPlausibleEmail(email: string): boolean {
	return email.length <= 254 && /^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email);
}

export type EmailLinkResult = 'sent' | 'invalid_email' | 'rate_limited' | 'captcha' | 'failed';

/**
 * A4. The result never depends on whether the address has an account: Supabase answers the same
 * either way, and every other error is mapped to a fixed result that does not mention the address.
 */
export async function requestEmailLink(auth: AuthClient, emailRaw: string, captchaToken?: string): Promise<EmailLinkResult> {
	const email = emailRaw.trim().toLowerCase();
	if (!isPlausibleEmail(email)) return 'invalid_email';
	const { error } = await auth.signInWithOtp({
		email,
		options: { shouldCreateUser: true, ...(captchaToken ? { captchaToken } : {}) }
	});
	if (!error) return 'sent';
	if (error.status === 429) return 'rate_limited';
	if (/captcha/i.test(error.message)) return 'captcha';
	return 'failed';
}

/** A5: returns the provider URL to redirect to, or null on failure. */
export async function startOAuth(auth: AuthClient, provider: string, origin: string): Promise<string | null> {
	if (provider !== 'google' && provider !== 'github') return null;
	const { data, error } = await auth.signInWithOAuth({
		provider,
		options: { redirectTo: `${origin}/auth/callback`, skipBrowserRedirect: true }
	});
	return error ? null : data.url;
}

/** A5: server-side code exchange. */
export async function finishOAuth(auth: AuthClient, code: string | null): Promise<boolean> {
	if (!code) return false;
	const { error } = await auth.exchangeCodeForSession(code);
	return !error;
}

/** A4: only the POST path calls this. A GET of /auth/confirm must never reach it. */
export async function confirmEmail(auth: AuthClient, tokenHash: string | null, type: string | null): Promise<boolean> {
	if (!tokenHash || type !== 'email' || tokenHash.length > 512) return false;
	const { error } = await auth.verifyOtp({ token_hash: tokenHash, type: 'email' });
	return !error;
}

export interface SessionUser {
	id: string;
	email: string;
	isAdmin: boolean;
}

/** Unauthenticated visitors go to /signin and come back afterwards. */
export function requireUser(user: SessionUser | null, url: URL): SessionUser {
	if (!user) redirect(303, `/signin?next=${encodeURIComponent(url.pathname + url.search)}`);
	return user;
}

export function isAdminUser(user: SessionUser | null): user is SessionUser {
	return !!user && user.isAdmin;
}
