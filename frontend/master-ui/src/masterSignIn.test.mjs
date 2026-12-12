import assert from 'node:assert/strict';
import test from 'node:test';
import {
  isSafeSignInUrl,
  parseMasterSignInStart,
  parseMasterSignInStatus,
  pollMasterSignIn,
} from './masterSignIn.mjs';

const AUTHORIZE = 'https://hivemind.example/authorize-master?redirect_uri=http%3A%2F%2F127.0.0.1%3A8082%2Fapi%2Fauth%2Fcallback&state=abc&code_challenge=def';

// A clock and sleep that advance together, so the polling cap can be tested without real waits.
function fakeClock() {
  let time = 0;
  return {
    now: () => time,
    sleep: async (milliseconds) => {
      time += milliseconds;
    },
  };
}

function keyOf(error) {
  return error?.uiMessage?.key ?? error?.message;
}

test('the sign-in start answer must carry a safe website page and succeed', () => {
  assert.equal(parseMasterSignInStart({ success: true, authorize_url: ` ${AUTHORIZE} ` }), AUTHORIZE);
  assert.equal(
    parseMasterSignInStart({ success: true, authorize_url: 'http://127.0.0.1:3000/authorize-master?state=x' }),
    'http://127.0.0.1:3000/authorize-master?state=x',
  );
  for (const payload of [
    { success: false, authorize_url: AUTHORIZE },
    { success: true, authorize_url: 'javascript:alert(1)' },
    { success: true, authorize_url: 'https://user:secret@hivemind.example/authorize-master' },
    { success: true, authorize_url: 'http://hivemind.example/authorize-master' },
    { success: true },
    null,
  ]) {
    assert.throws(() => parseMasterSignInStart(payload), (error) => keyOf(error) === 'Sign-in could not be started. Try again.');
  }
});

test('isSafeSignInUrl allows https and loopback http only', () => {
  assert.equal(isSafeSignInUrl('https://hivemind.example/x'), true);
  assert.equal(isSafeSignInUrl('http://localhost:3000/x'), true);
  assert.equal(isSafeSignInUrl('http://hivemind.example/x'), false);
  assert.equal(isSafeSignInUrl('not a url'), false);
});

test('only an authorized status carries the identity and the token', () => {
  assert.deepEqual(parseMasterSignInStatus({ success: true, state: 'idle' }), { state: 'idle', username: '', token: '' });
  assert.deepEqual(parseMasterSignInStatus({ success: true, state: 'pending', token: 'leaked' }), {
    state: 'pending',
    username: '',
    token: '',
  });
  assert.deepEqual(
    parseMasterSignInStatus({ success: true, state: 'authorized', username: ' alice ', token: ' session-token ' }),
    { state: 'authorized', username: 'alice', token: 'session-token' },
  );
  for (const payload of [{ state: 'expired' }, { state: ['authorized'] }, {}, null, 'authorized']) {
    assert.deepEqual(parseMasterSignInStatus(payload), { state: 'failed', username: '', token: '' });
  }
});

test('polling returns the token and username once the website authorizes the console', async () => {
  const clock = fakeClock();
  const answers = [
    { state: 'pending' },
    { state: 'pending' },
    { state: 'authorized', username: 'alice', token: 'session-token' },
  ];
  let reads = 0;
  const result = await pollMasterSignIn({
    readStatus: async () => answers[reads++],
    now: clock.now,
    sleep: clock.sleep,
    intervalMs: 1000,
    timeoutMs: 60_000,
  });
  assert.deepEqual(result, { token: 'session-token', username: 'alice' });
  assert.equal(reads, 3);
});

test('polling stops with a message when the website reports a failure', async () => {
  const clock = fakeClock();
  await assert.rejects(
    pollMasterSignIn({
      readStatus: async () => ({ state: 'failed', message: 'server text is not shown' }),
      now: clock.now,
      sleep: clock.sleep,
    }),
    (error) => keyOf(error) === 'Sign-in was not completed on the Hivemind website.',
  );
});

test('an authorized answer without a token or username is refused', async () => {
  const clock = fakeClock();
  for (const payload of [
    { state: 'authorized', username: 'alice' },
    { state: 'authorized', token: 'session-token' },
    { state: 'authorized', username: 'alice', token: '   ' },
  ]) {
    await assert.rejects(
      pollMasterSignIn({ readStatus: async () => payload, now: clock.now, sleep: clock.sleep }),
      (error) => keyOf(error) === 'Sign-in response was incomplete.',
    );
  }
});

test('a pending attempt that never completes times out at the cap', async () => {
  const clock = fakeClock();
  await assert.rejects(
    pollMasterSignIn({
      readStatus: async () => ({ state: 'pending' }),
      now: clock.now,
      sleep: clock.sleep,
      intervalMs: 1000,
      timeoutMs: 5_000,
    }),
    (error) => keyOf(error) === 'Sign-in timed out. Please try again.',
  );
});

test('a failed status read is retried until the cap, not treated as the answer', async () => {
  const clock = fakeClock();
  let reads = 0;
  const result = await pollMasterSignIn({
    readStatus: async () => {
      reads += 1;
      if (reads < 3) throw new Error('control API busy');
      return { state: 'authorized', username: 'alice', token: 'session-token' };
    },
    now: clock.now,
    sleep: clock.sleep,
    intervalMs: 1000,
  });
  assert.equal(result.token, 'session-token');
  assert.equal(reads, 3);
});

test('cancelling the wait stops the polling with an abort error', async () => {
  const controller = new AbortController();
  const clock = fakeClock();
  let reads = 0;
  await assert.rejects(
    pollMasterSignIn({
      readStatus: async () => {
        reads += 1;
        controller.abort();
        return { state: 'pending' };
      },
      signal: controller.signal,
      now: clock.now,
      sleep: clock.sleep,
    }),
    (error) => error.name === 'AbortError',
  );
  assert.equal(reads, 1);
});

test('polling needs a status reader', async () => {
  await assert.rejects(pollMasterSignIn({}), /A sign-in status reader is required/);
});
