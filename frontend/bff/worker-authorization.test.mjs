import assert from 'node:assert/strict';
import test from 'node:test';
import * as grpc from '@grpc/grpc-js';
import { createAccountApi } from './account-api.mjs';
import { createWorkerAuthorizationStore } from './worker-authorization.mjs';

const ORIGIN = 'http://127.0.0.1:3100';
const CALLBACK = 'http://127.0.0.1:18080/api/auth/callback';
const MASTER_CALLBACK = 'http://127.0.0.1:8082/api/auth/callback';
const STATE = 'state-'.padEnd(32, 'x');
// The RFC 7636 Appendix B pair. The S256 challenge must match it exactly.
const VERIFIER = 'dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk';
const CHALLENGE = 'E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM';
const SESSION = 'session-token-value';
const VALID_APPROVE = { redirect_uri: CALLBACK, state: STATE, code_challenge: CHALLENGE };
const VALID_MASTER_APPROVE = { redirect_uri: MASTER_CALLBACK, state: STATE, code_challenge: CHALLENGE };

// A user service that records each call and answers with the given reply. An Error is thrown.
function accountService(reply = { success: true, username: 'alice' }) {
  const calls = [];
  const callUserService = async (method, request) => {
    calls.push({ method, request });
    if (reply instanceof Error) throw reply;
    return reply;
  };
  return { calls, callUserService };
}

function makeApi({ service = accountService(), store = createWorkerAuthorizationStore() } = {}) {
  const api = createAccountApi({ env: {}, callUserService: service.callUserService, workerAuth: store });
  return { api, store, calls: service.calls };
}

function approveRequest(body, { cookie = `hivemind_session=${SESSION}`, extra = {}, route = 'worker-approve' } = {}) {
  return new Request(`${ORIGIN}/api/${route}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', ...(cookie ? { cookie } : {}), ...extra },
    body: JSON.stringify(body),
  });
}

function exchangeRequest(body, route = 'worker-exchange') {
  return new Request(`${ORIGIN}/api/${route}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
}

async function send(api, request) {
  const response = await api.handle(request);
  return { status: response.status, body: await response.json(), headers: response.headers };
}

test('the store redeems a code once, and only with the matching verifier', () => {
  const store = createWorkerAuthorizationStore();
  const { code } = store.issue({ token: 'token-a', username: 'alice', codeChallenge: CHALLENGE, client: 'worker' });
  assert.deepEqual(store.redeem({ code, codeVerifier: VERIFIER, client: 'worker' }), { token: 'token-a', username: 'alice' });
  assert.equal(store.redeem({ code, codeVerifier: VERIFIER, client: 'worker' }), null);
});

test('a wrong verifier uses the code up, so the right verifier no longer works', () => {
  const store = createWorkerAuthorizationStore();
  const { code } = store.issue({ token: 'token-a', username: 'alice', codeChallenge: CHALLENGE, client: 'worker' });
  assert.equal(store.redeem({ code, codeVerifier: 'x'.repeat(43), client: 'worker' }), null);
  assert.equal(store.redeem({ code, codeVerifier: VERIFIER, client: 'worker' }), null);
});

test('a code is redeemed only by the app it was issued for', () => {
  const store = createWorkerAuthorizationStore();
  const { code } = store.issue({ token: 'token-a', username: 'alice', codeChallenge: CHALLENGE, client: 'master' });
  assert.equal(store.redeem({ code, codeVerifier: VERIFIER, client: 'worker' }), null);
  // The wrong app uses the code up, as a wrong verifier does.
  assert.equal(store.redeem({ code, codeVerifier: VERIFIER, client: 'master' }), null);
});

test('the store refuses to issue a code for an unknown app or for no app', () => {
  const store = createWorkerAuthorizationStore();
  assert.throws(() => store.issue({ token: 't', username: 'a', codeChallenge: CHALLENGE, client: 'desktop' }), TypeError);
  assert.throws(() => store.issue({ token: 't', username: 'a', codeChallenge: CHALLENGE }), TypeError);
});

test('a code expires after its lifetime', () => {
  let time = 1_000;
  const store = createWorkerAuthorizationStore({ now: () => time, ttlMs: 60_000 });
  const { code } = store.issue({ token: 'token-a', username: 'alice', codeChallenge: CHALLENGE, client: 'worker' });
  time += 60_000;
  assert.equal(store.redeem({ code, codeVerifier: VERIFIER, client: 'worker' }), null);
});

test('the store refuses new codes while too many are waiting', () => {
  const store = createWorkerAuthorizationStore({ limit: 2 });
  assert.ok(store.issue({ token: 't1', username: 'a', codeChallenge: CHALLENGE, client: 'worker' }));
  assert.ok(store.issue({ token: 't2', username: 'b', codeChallenge: CHALLENGE, client: 'worker' }));
  assert.equal(store.issue({ token: 't3', username: 'c', codeChallenge: CHALLENGE, client: 'worker' }), null);
});

test('approval needs a signed-in session and refuses a cross-site cookie', async () => {
  const { api, calls } = makeApi();
  assert.equal((await send(api, approveRequest(VALID_APPROVE, { cookie: '' }))).status, 401);
  const crossSite = await send(api, approveRequest(VALID_APPROVE, { extra: { 'sec-fetch-site': 'cross-site' } }));
  assert.equal(crossSite.status, 403);
  assert.equal(crossSite.body.code, 'cross_site_refused');
  assert.equal(calls.length, 0);
});

test('approval rejects any callback address other than the loopback callback of the app', async () => {
  const { api, calls } = makeApi();
  for (const redirect_uri of [
    'https://evil.example/api/auth/callback',
    'http://127.0.0.1:18080/api/other',
    'http://example.com:18080/api/auth/callback',
  ]) {
    const response = await send(api, approveRequest({ ...VALID_APPROVE, redirect_uri }));
    assert.equal(response.status, 400);
    assert.equal(response.body.code, 'invalid_request');
    const master = await send(api, approveRequest({ ...VALID_MASTER_APPROVE, redirect_uri }, { route: 'master-approve' }));
    assert.equal(master.status, 400);
    assert.equal(master.body.code, 'invalid_request');
  }
  assert.equal(calls.length, 0);
});

test('approval turns the session into a one-time code in the callback address', async () => {
  const { api, store, calls } = makeApi();
  const response = await send(api, approveRequest(VALID_APPROVE));
  assert.equal(response.status, 200);
  assert.equal(response.headers.get('cache-control'), 'no-store');
  const url = new URL(response.body.redirect_url);
  assert.equal(url.origin + url.pathname, CALLBACK);
  assert.equal(url.searchParams.get('state'), STATE);
  assert.match(url.searchParams.get('code'), /^[A-Za-z0-9_-]{43}$/);
  assert.equal(response.body.redirect_url.includes(SESSION), false, 'the session token must not appear in the URL');
  assert.equal(calls[0].request.token, SESSION);
  assert.equal(store.size(), 1);
});

test('the Worker exchanges the code and its verifier for the token, once', async () => {
  const { api } = makeApi();
  const approved = await send(api, approveRequest(VALID_APPROVE));
  const code = new URL(approved.body.redirect_url).searchParams.get('code');

  const exchanged = await send(api, exchangeRequest({ code, code_verifier: VERIFIER }));
  assert.equal(exchanged.status, 200);
  assert.equal(exchanged.headers.get('cache-control'), 'no-store');
  assert.deepEqual({ token: exchanged.body.token, username: exchanged.body.username }, { token: SESSION, username: 'alice' });

  const again = await send(api, exchangeRequest({ code, code_verifier: VERIFIER }));
  assert.equal(again.status, 400);
  assert.equal(again.body.code, 'invalid_code');
});

test('the Master approves and exchanges through its own routes, and the code works once', async () => {
  const { api } = makeApi();
  const approved = await send(api, approveRequest(VALID_MASTER_APPROVE, { route: 'master-approve' }));
  assert.equal(approved.status, 200);
  assert.equal(approved.headers.get('cache-control'), 'no-store');
  const url = new URL(approved.body.redirect_url);
  assert.equal(url.origin + url.pathname, MASTER_CALLBACK);
  assert.equal(url.searchParams.get('state'), STATE);
  assert.equal(approved.body.redirect_url.includes(SESSION), false, 'the session token must not appear in the URL');
  const code = url.searchParams.get('code');

  const exchanged = await send(api, exchangeRequest({ code, code_verifier: VERIFIER }, 'master-exchange'));
  assert.equal(exchanged.status, 200);
  assert.deepEqual({ token: exchanged.body.token, username: exchanged.body.username }, { token: SESSION, username: 'alice' });

  const again = await send(api, exchangeRequest({ code, code_verifier: VERIFIER }, 'master-exchange'));
  assert.equal(again.status, 400);
  assert.equal(again.body.code, 'invalid_code');
});

test('a Master code is refused at the Worker route, and a Worker code at the Master route', async () => {
  const { api } = makeApi();
  const master = await send(api, approveRequest(VALID_MASTER_APPROVE, { route: 'master-approve' }));
  const masterCode = new URL(master.body.redirect_url).searchParams.get('code');
  const crossed = await send(api, exchangeRequest({ code: masterCode, code_verifier: VERIFIER }, 'worker-exchange'));
  assert.equal(crossed.status, 400);
  assert.equal(crossed.body.code, 'invalid_code');

  const worker = await send(api, approveRequest(VALID_APPROVE));
  const workerCode = new URL(worker.body.redirect_url).searchParams.get('code');
  const crossedBack = await send(api, exchangeRequest({ code: workerCode, code_verifier: VERIFIER }, 'master-exchange'));
  assert.equal(crossedBack.status, 400);
  assert.equal(crossedBack.body.code, 'invalid_code');
});

test('an exchange with the wrong verifier fails and the code is then unusable', async () => {
  const { api } = makeApi();
  const approved = await send(api, approveRequest(VALID_APPROVE));
  const code = new URL(approved.body.redirect_url).searchParams.get('code');

  const wrong = await send(api, exchangeRequest({ code, code_verifier: 'v'.repeat(43) }));
  assert.equal(wrong.status, 400);
  assert.equal(wrong.body.code, 'invalid_code');
  const right = await send(api, exchangeRequest({ code, code_verifier: VERIFIER }));
  assert.equal(right.status, 400);
});

test('an exchange with malformed values is refused before the store is read', async () => {
  const { api, store } = makeApi();
  store.issue({ token: 't', username: 'alice', codeChallenge: CHALLENGE, client: 'worker' });
  const response = await send(api, exchangeRequest({ code: 'short', code_verifier: VERIFIER }));
  assert.equal(response.status, 400);
  assert.equal(response.body.code, 'invalid_request');
  assert.equal(store.size(), 1);
});

test('approval stops when the account service rejects the session or is unavailable', async () => {
  const rejected = makeApi({ service: accountService({ success: false }) });
  const refused = await send(rejected.api, approveRequest(VALID_APPROVE));
  assert.equal(refused.status, 401);
  assert.equal(refused.body.code, 'session_expired');
  assert.equal(rejected.store.size(), 0);

  const down = makeApi({ service: accountService(Object.assign(new Error('unavailable'), { code: grpc.status.UNAVAILABLE })) });
  const unavailable = await send(down.api, approveRequest(VALID_APPROVE));
  assert.equal(unavailable.status, 503);
  assert.equal(unavailable.body.code, 'service_unavailable');
  assert.equal(down.store.size(), 0);
});

test('approval reports busy when no more codes can be held', async () => {
  const { api } = makeApi({ store: createWorkerAuthorizationStore({ limit: 0 }) });
  const response = await send(api, approveRequest(VALID_APPROVE));
  assert.equal(response.status, 503);
  assert.equal(response.body.code, 'busy');
});
