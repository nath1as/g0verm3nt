// Generates an Ed25519 key pair for signing access tokens (spec A7) and prints .dev.vars lines.
import { webcrypto as crypto } from 'node:crypto';

const kp = await crypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify']);
const priv = await crypto.subtle.exportKey('jwk', kp.privateKey);
const kid = 'k' + new Date().toISOString().slice(0, 10).replaceAll('-', '') + '-' + crypto.randomUUID().slice(0, 8);
const privateJwk = { kty: priv.kty, crv: priv.crv, x: priv.x, d: priv.d };
const publicJwk = { kty: priv.kty, crv: priv.crv, x: priv.x, alg: 'EdDSA', use: 'sig', kid };

console.log('# Put these two lines in .dev.vars (local) and set them as Worker secrets (production).');
console.log('# The first line is SECRET. Never commit it.\n');
console.log(`JWT_PRIVATE_JWK='${JSON.stringify(privateJwk)}'`);
console.log(`JWT_KID=${kid}\n`);
console.log('# Public key, for pinning in the gateway (also served at /.well-known/jwks.json):');
console.log(JSON.stringify({ keys: [publicJwk] }, null, 2));
