import { describe, expect, it } from 'vitest';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';

function walk(dir: string, out: string[] = []): string[] {
	for (const name of readdirSync(dir)) {
		const p = join(dir, name);
		if (statSync(p).isDirectory()) walk(p, out);
		else out.push(p);
	}
	return out;
}

const root = join(import.meta.dirname, '..');
const src = walk(join(root, 'src'));

/** Files SvelteKit guarantees never reach the browser bundle. */
const serverOnly = (p: string) => /\/src\/lib\/server\//.test(p) || /\.server\.(ts|js)$/.test(p) || /\/\+server\.(ts|js)$/.test(p);

describe('secrets stay on the server (B1)', () => {
	it('the service-role key is referenced only from server-only files', () => {
		const offenders = src.filter((p) => /SUPABASE_SERVICE_ROLE_KEY|service_role/i.test(readFileSync(p, 'utf8'))).filter((p) => !serverOnly(p));
		expect(offenders.map((p) => relative(root, p))).toEqual([]);
	});

	it('no client-reachable file imports from $lib/server or private env', () => {
		const clientReachable = src.filter((p) => !serverOnly(p) && !/\/src\/hooks\.server/.test(p) && !p.endsWith('.d.ts') && /\.(svelte|ts|js)$/.test(p));
		const offenders = clientReachable.filter((p) => /\$lib\/server|\$env\/(static|dynamic)\/private/.test(readFileSync(p, 'utf8')));
		expect(offenders.map((p) => relative(root, p))).toEqual([]);
	});

	it('the .dev.vars example lists every required variable and no values for secrets', () => {
		const ex = readFileSync(join(root, '.dev.vars.example'), 'utf8');
		for (const k of ['PUBLIC_SUPABASE_URL', 'PUBLIC_SUPABASE_ANON_KEY', 'SUPABASE_SERVICE_ROLE_KEY', 'JWT_PRIVATE_JWK', 'JWT_KID', 'ADMIN_EMAILS', 'PUBLIC_TURNSTILE_SITE_KEY']) {
			expect(ex).toMatch(new RegExp(`^${k}=$`, 'm'));
		}
	});

	it('.dev.vars is git-ignored', () => {
		expect(readFileSync(join(root, '.gitignore'), 'utf8')).toMatch(/^\.dev\.vars$/m);
	});
});

describe('self-contained (B1)', () => {
	it('no source file imports from outside web/', () => {
		const files = [...src, ...walk(join(root, 'tests')), ...walk(join(root, 'keepalive')), ...walk(join(root, 'scripts'))].filter((p) => /\.(ts|js|mjs|svelte)$/.test(p));
		const bad: string[] = [];
		for (const p of files) {
			for (const m of readFileSync(p, 'utf8').matchAll(/from\s+['"](\.[^'"]+)['"]/g)) {
				const target = join(p, '..', m[1]);
				if (relative(root, target).startsWith('..')) bad.push(`${relative(root, p)} -> ${m[1]}`);
			}
		}
		expect(bad).toEqual([]);
	});
});
