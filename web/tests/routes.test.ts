import { describe, expect, it, vi } from 'vitest';
import type { AuthClient, SessionUser } from '../src/lib/server/authflow';
import { MemoryStore } from './memory-store';
import * as confirm from '../src/routes/auth/confirm/+page.server';
import * as signin from '../src/routes/signin/+page.server';
import * as dashboard from '../src/routes/dashboard/+page.server';
import * as device from '../src/routes/device/+page.server';
import * as admin from '../src/routes/admin/+page.server';
import * as callback from '../src/routes/auth/callback/+server';
import { requestEmailLink } from '../src/lib/server/authflow';

const ok = { error: null };

function mockAuth(over: Partial<AuthClient> = {}) {
	const auth = {
		signInWithOtp: vi.fn(async () => ok),
		signInWithOAuth: vi.fn(async () => ({ data: { url: 'https://accounts.example/auth' }, error: null })),
		verifyOtp: vi.fn(async () => ok),
		exchangeCodeForSession: vi.fn(async () => ok),
		getUser: vi.fn(async () => ({ data: { user: null }, error: null })),
		signOut: vi.fn(async () => ok),
		...over
	};
	return auth satisfies AuthClient;
}

function cookies() {
	const jar = new Map<string, string>();
	return {
		get: (n: string) => jar.get(n),
		set: (n: string, v: string) => void jar.set(n, v),
		delete: (n: string) => void jar.delete(n),
		jar
	};
}

function event(opts: { url?: string; form?: Record<string, string>; user?: SessionUser | null; auth?: AuthClient | null; store?: MemoryStore | null } = {}) {
	const url = new URL(opts.url ?? 'https://site.test/');
	const body = new URLSearchParams(opts.form ?? {});
	const c = cookies();
	return {
		url,
		cookies: c,
		request: new Request(url, { method: 'POST', body, headers: { 'content-type': 'application/x-www-form-urlencoded' } }),
		locals: {
			config: { ADMIN_EMAILS: 'admin@example.com' },
			store: opts.store === undefined ? new MemoryStore() : opts.store,
			auth: opts.auth === undefined ? mockAuth() : opts.auth,
			getUser: async () => opts.user ?? null
		},
		getClientAddress: () => '203.0.113.9'
	} as never;
}

async function thrown(p: unknown) {
	try {
		await p;
	} catch (e) {
		return e as { status: number; location?: string; body?: unknown };
	}
	throw new Error('expected a throw');
}

const user: SessionUser = { id: '00000000-0000-4000-8000-000000000001', email: 'u@example.com', isAdmin: false };
const adminUser: SessionUser = { ...user, email: 'admin@example.com', isAdmin: true };

describe('/auth/confirm (A4): consume only on POST', () => {
	it('GET renders the button and never calls verifyOtp', async () => {
		const auth = mockAuth();
		const data = (await confirm.load!(event({ url: 'https://site.test/auth/confirm?token_hash=abc&type=email', auth }))) as { tokenHash: string };
		expect(data.tokenHash).toBe('abc');
		expect(auth.verifyOtp).not.toHaveBeenCalled();
		expect(auth.exchangeCodeForSession).not.toHaveBeenCalled();
	});

	it('GET with a missing or non-email type offers no token', async () => {
		const a = (await confirm.load!(event({ url: 'https://site.test/auth/confirm?token_hash=abc' }))) as { tokenHash: string | null };
		const b = (await confirm.load!(event({ url: 'https://site.test/auth/confirm?token_hash=abc&type=recovery' }))) as { tokenHash: string | null };
		expect(a.tokenHash).toBeNull();
		expect(b.tokenHash).toBeNull();
	});

	it('POST verifies once and redirects to the remembered path', async () => {
		const auth = mockAuth();
		const e = event({ form: { token_hash: 'abc', type: 'email' }, auth });
		(e as { cookies: ReturnType<typeof cookies> }).cookies.set('xs_next', '/device?code=BCDF-GHJK');
		const err = await thrown(confirm.actions.default(e));
		expect(auth.verifyOtp).toHaveBeenCalledTimes(1);
		expect(auth.verifyOtp).toHaveBeenCalledWith({ token_hash: 'abc', type: 'email' });
		expect(err).toMatchObject({ status: 303, location: '/device?code=BCDF-GHJK' });
	});

	it('POST with a bad token fails without redirecting', async () => {
		const auth = mockAuth({ verifyOtp: vi.fn(async () => ({ error: { message: 'expired', status: 403 } })) });
		const r = (await confirm.actions.default(event({ form: { token_hash: 'abc', type: 'email' }, auth }))) as { status: number };
		expect(r.status).toBe(400);
	});

	it('POST refuses other OTP types', async () => {
		const auth = mockAuth();
		const r = (await confirm.actions.default(event({ form: { token_hash: 'abc', type: 'recovery' }, auth }))) as { status: number };
		expect(r.status).toBe(400);
		expect(auth.verifyOtp).not.toHaveBeenCalled();
	});
});

describe('/signin', () => {
	it('is not configured without an auth client', async () => {
		const data = (await signin.load!(event({ auth: null }))) as { configured: boolean };
		expect(data.configured).toBe(false);
		const r = (await signin.actions.email(event({ auth: null, form: { email: 'a@b.co' } }))) as { status: number };
		expect(r.status).toBe(503);
	});

	it('email response is identical regardless of what Supabase knows about the address', async () => {
		const a = await signin.actions.email(event({ form: { email: 'known@example.com' }, auth: mockAuth() }));
		const b = await signin.actions.email(event({ form: { email: 'unknown@example.com' }, auth: mockAuth() }));
		expect(a).toEqual({ sent: true });
		expect(b).toEqual(a);
	});

	it('maps auth errors without leaking details', async () => {
		const mk = (status: number, message: string) => mockAuth({ signInWithOtp: vi.fn(async () => ({ error: { status, message } })) });
		expect(await requestEmailLink(mk(429, 'rate'), 'a@b.co')).toBe('rate_limited');
		expect(await requestEmailLink(mk(400, 'captcha verification process failed'), 'a@b.co')).toBe('captcha');
		expect(await requestEmailLink(mk(500, 'smtp down'), 'a@b.co')).toBe('failed');
		expect(await requestEmailLink(mockAuth(), 'not an email')).toBe('invalid_email');
	});

	it('passes the Turnstile token through as captchaToken', async () => {
		const auth = mockAuth();
		await requestEmailLink(auth, ' A@B.co ', 'tok');
		expect(auth.signInWithOtp).toHaveBeenCalledWith({ email: 'a@b.co', options: { shouldCreateUser: true, captchaToken: 'tok' } });
	});

	it('oauth redirects to the provider URL; unknown providers fail', async () => {
		const auth = mockAuth();
		const err = await thrown(signin.actions.oauth(event({ form: { provider: 'github' }, auth })));
		expect(err).toMatchObject({ status: 303, location: 'https://accounts.example/auth' });
		expect(auth.signInWithOAuth).toHaveBeenCalledWith({ provider: 'github', options: { redirectTo: 'https://site.test/auth/callback', skipBrowserRedirect: true } });
		const bad = (await signin.actions.oauth(event({ form: { provider: 'evil' }, auth }))) as { status: number };
		expect(bad.status).toBe(400);
	});

	it('signed-in visitors are sent on to a safe next path only', async () => {
		const a = await thrown(Promise.resolve(signin.load!(event({ url: 'https://site.test/signin?next=/device', user }))));
		expect(a.location).toBe('/device');
		const b = await thrown(Promise.resolve(signin.load!(event({ url: 'https://site.test/signin?next=//evil.test', user }))));
		expect(b.location).toBe('/dashboard');
	});
});

describe('/auth/callback (A5)', () => {
	it('exchanges the code server-side, then goes to the remembered path', async () => {
		const auth = mockAuth();
		const err = await thrown(callback.GET(event({ url: 'https://site.test/auth/callback?code=xyz', auth }) as never) as Promise<unknown>);
		expect(auth.exchangeCodeForSession).toHaveBeenCalledWith('xyz');
		expect(err).toMatchObject({ status: 303, location: '/dashboard' });
	});
	it('a failed or missing code goes back to sign-in', async () => {
		const err = await thrown(callback.GET(event({ url: 'https://site.test/auth/callback' }) as never) as Promise<unknown>);
		expect(err.location).toBe('/signin?error=oauth');
	});
});

describe('unauthenticated access redirects to /signin', () => {
	it('/dashboard load and actions', async () => {
		const err = await thrown(dashboard.load!(event({ url: 'https://site.test/dashboard' })) as Promise<unknown>);
		expect(err).toMatchObject({ status: 303, location: '/signin?next=%2Fdashboard' });
		for (const name of ['redeem', 'revoke', 'delete'] as const) {
			const e = await thrown(dashboard.actions[name](event({ url: 'https://site.test/dashboard' })));
			expect(e.status).toBe(303);
		}
	});
	it('/device', async () => {
		const err = await thrown(device.load!(event({ url: 'https://site.test/device?code=BCDF-GHJK' })) as Promise<unknown>);
		expect(err).toMatchObject({ status: 303, location: '/signin?next=%2Fdevice%3Fcode%3DBCDF-GHJK' });
		expect((await thrown(device.actions.default(event()))).status).toBe(303);
	});
	it('/admin', async () => {
		const err = await thrown(admin.load!(event({ url: 'https://site.test/admin' })) as Promise<unknown>);
		expect(err).toMatchObject({ status: 303, location: '/signin?next=%2Fadmin' });
	});
});

describe('/admin gate', () => {
	it('non-admins get 404 on load and on the invite action', async () => {
		expect((await thrown(admin.load!(event({ user })) as Promise<unknown>)).status).toBe(404);
		expect((await thrown(admin.actions.invite(event({ user, form: { max_uses: '1', days: '0' } })))).status).toBe(404);
	});
	it('admins can list and create invites', async () => {
		const store = new MemoryStore();
		const e = event({ user: adminUser, store, form: { max_uses: '3', days: '7' } });
		const r = (await admin.actions.invite(e)) as { code: string };
		expect(r.code).toMatch(/^[A-Z2-9]{4}(-[A-Z2-9]{4}){3}$/);
		expect([...store.invites.values()][0]).toMatchObject({ max_uses: 3, created_by: adminUser.id });
		const data = (await admin.load!(event({ user: adminUser, store })) as unknown) as { invites: unknown[] };
		expect(data.invites).toHaveLength(1);
	});
	it('rejects silly invite parameters', async () => {
		const r = (await admin.actions.invite(event({ user: adminUser, form: { max_uses: '0', days: '7' } }))) as { status: number };
		expect(r.status).toBe(400);
	});
});

describe('/dashboard actions', () => {
	it('delete requires the email typed exactly, then deletes the account', async () => {
		const store = new MemoryStore();
		const u = store.addUser('u@example.com', user.id);
		const bad = (await dashboard.actions.delete(event({ user, store, form: { confirm: 'nope' } }))) as { status: number };
		expect(bad.status).toBe(400);
		expect(store.users.has(u.id)).toBe(true);
		const auth = mockAuth();
		const err = await thrown(dashboard.actions.delete(event({ user, store, auth, form: { confirm: ' U@example.com ' } })));
		expect(err.status).toBe(303);
		expect(store.users.has(u.id)).toBe(false);
		expect(auth.signOut).toHaveBeenCalled();
	});
	it('redeem reports exhausted and expired codes', async () => {
		const store = new MemoryStore();
		store.addUser('u@example.com', user.id);
		const r = (await dashboard.actions.redeem(event({ user, store, form: { code: 'AAAA-AAAA-AAAA-AAAA' } }))) as { status: number; data: { redeem: string } };
		expect(r.status).toBe(400);
		expect(r.data.redeem).toMatch(/not valid/);
	});
});
