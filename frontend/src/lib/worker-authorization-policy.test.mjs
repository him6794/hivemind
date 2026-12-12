import assert from 'node:assert/strict';
import test from 'node:test';
import {
  buildWorkerCallbackUrl,
  isValidAuthorizationCode,
  isValidCodeChallenge,
  isValidCodeVerifier,
  isValidWorkerRedirectUri,
  isValidWorkerState,
  parseWorkerAuthorizationQuery,
} from './worker-authorization-policy.mjs';

const CALLBACK = 'http://127.0.0.1:18080/api/auth/callback';
const STATE = 'a'.repeat(32);
const CHALLENGE = 'E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM';

test('only the loopback callback on the fixed path is a valid redirect', () => {
  assert.equal(isValidWorkerRedirectUri(CALLBACK), true);
  assert.equal(isValidWorkerRedirectUri('http://localhost:18080/api/auth/callback'), true);
  assert.equal(isValidWorkerRedirectUri('https://127.0.0.1:18080/api/auth/callback'), false);
  assert.equal(isValidWorkerRedirectUri('http://example.com:18080/api/auth/callback'), false);
  assert.equal(isValidWorkerRedirectUri('http://127.0.0.1:18080/api/other'), false);
  assert.equal(isValidWorkerRedirectUri('http://127.0.0.1:18080/api/auth/callback?x=1'), false);
  assert.equal(isValidWorkerRedirectUri('http://127.0.0.1:0/api/auth/callback'), false);
  assert.equal(isValidWorkerRedirectUri('http://127.0.0.1:65536/api/auth/callback'), false);
  assert.equal(isValidWorkerRedirectUri('http://127.0.0.1:018080/api/auth/callback'), false);
  assert.equal(isValidWorkerRedirectUri(undefined), false);
});

test('state, challenge, verifier and code have the expected lengths and alphabet', () => {
  assert.equal(isValidWorkerState('a'.repeat(22)), true);
  assert.equal(isValidWorkerState('a'.repeat(21)), false);
  assert.equal(isValidWorkerState('a b'.padEnd(30, 'c')), false);
  assert.equal(isValidCodeChallenge(CHALLENGE), true);
  assert.equal(isValidCodeChallenge(CHALLENGE.slice(1)), false);
  assert.equal(isValidCodeVerifier('v'.repeat(43)), true);
  assert.equal(isValidCodeVerifier('v'.repeat(42)), false);
  assert.equal(isValidCodeVerifier('v'.repeat(129)), false);
  assert.equal(isValidAuthorizationCode('c'.repeat(43)), true);
  assert.equal(isValidAuthorizationCode('c'.repeat(42)), false);
});

test('a query string is accepted only when all three values are present and valid', () => {
  const query = `?redirect_uri=${encodeURIComponent(CALLBACK)}&state=${STATE}&code_challenge=${CHALLENGE}`;
  assert.deepEqual(parseWorkerAuthorizationQuery(query), {
    ok: true,
    redirectUri: CALLBACK,
    state: STATE,
    codeChallenge: CHALLENGE,
  });
  assert.deepEqual(parseWorkerAuthorizationQuery(query.replace(/&state=[^&]*/, '')), { ok: false });
  assert.deepEqual(parseWorkerAuthorizationQuery(query.replace(CHALLENGE, 'short')), { ok: false });
  assert.deepEqual(parseWorkerAuthorizationQuery(''), { ok: false });
});

test('the callback URL carries the code and state, and an error without a code', () => {
  const approved = buildWorkerCallbackUrl(CALLBACK, { code: 'x'.repeat(43), state: STATE });
  const url = new URL(approved);
  assert.equal(url.origin + url.pathname, CALLBACK);
  assert.equal(url.searchParams.get('code'), 'x'.repeat(43));
  assert.equal(url.searchParams.get('state'), STATE);

  const denied = new URL(buildWorkerCallbackUrl(CALLBACK, { error: 'access_denied', state: STATE }));
  assert.equal(denied.searchParams.get('error'), 'access_denied');
  assert.equal(denied.searchParams.has('code'), false);
});

test('the callback URL builder refuses any address other than the Worker callback', () => {
  assert.throws(() => buildWorkerCallbackUrl('https://evil.example/api/auth/callback', { state: STATE }), TypeError);
  assert.throws(() => buildWorkerCallbackUrl('http://127.0.0.1:18080/', { state: STATE }), TypeError);
});
