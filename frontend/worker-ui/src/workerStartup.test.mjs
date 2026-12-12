import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import {
  WEB_AUTHORIZATION_POLL_INTERVAL_MS,
  WEB_AUTHORIZATION_TIMEOUT_MS,
  WorkerFetchTimeoutError,
  WorkerLoginError,
  WorkerStartupError,
  createSetupAttemptController,
  createWorkerStartupStatusReader,
  fetchWithDeadline,
  getWorkerLoginError,
  getWorkerSetupErrorMessage,
  isCurrentSessionAttempt,
  normalizeWorkerStartupStatus,
  parseWebAuthorizationStart,
  parseWebAuthorizationStatus,
  pollWebAuthorization,
  waitForWorkerStartup,
} from './workerStartup.mjs';

describe('Worker sign-in failures', () => {
  const signInMessage = (error, options = {}) => getWorkerSetupErrorMessage(error, { kind: 'login', ...options });

  it('uses service guidance for gateway failures without forwarding upstream details', () => {
    const error = getWorkerLoginError({
      ok: false,
      status: 502,
      data: { success: false, message: 'VPN/nodepool bootstrap failed: website-api login returned HTTP 502 Bad Gateway with invalid JSON: error code: 502 password=fixture-secret' },
    });
    assert.ok(error instanceof WorkerLoginError);
    assert.equal(error.status, 502);
    assert.equal(signInMessage(error), 'The sign-in service could not complete this request. Please try again later.');
    assert.doesNotMatch(JSON.stringify(error), /website-api|fixture-secret|password=/);
    assert.doesNotMatch(signInMessage(error), /username|password|VPN\/nodepool/);
    for (const status of [500, 503, 504]) {
      assert.equal(signInMessage(getWorkerLoginError({ ok: false, status, data: {} })), signInMessage(error));
    }
  });

  it('does not assert that 401 or 403 proves the password was wrong', () => {
    for (const status of [401, 403]) {
      const error = getWorkerLoginError({ ok: false, status, data: { message: 'Internal auth failure' } });
      assert.equal(signInMessage(error), 'The sign-in request was not accepted. Check your sign-in details or try again later.');
      assert.doesNotMatch(signInMessage(error), /incorrect|wrong|Internal auth failure/);
    }
  });

  it('separates rate limits from credential and gateway failures', () => {
    assert.equal(
      signInMessage(getWorkerLoginError({ ok: false, status: 429, data: {} })),
      'Too many sign-in attempts. Please wait before trying again.',
    );
  });

  it('separates local connection failures from timeouts', () => {
    assert.equal(signInMessage(new WorkerLoginError('network')), 'The Worker app could not be reached. Make sure it is open, then try again.');
    assert.equal(signInMessage(new WorkerFetchTimeoutError()), 'The Worker app did not respond in time. Make sure it is open, then try again.');
  });

  it('requires a successful response and a nonempty string token', () => {
    assert.equal(getWorkerLoginError({ ok: true, status: 200, data: { success: true, token: ' fixture-session ' } }), null);
    for (const token of [undefined, null, '', '   ', false, 42, {}]) {
      const error = getWorkerLoginError({ ok: true, status: 200, data: { success: true, token } });
      assert.equal(error.kind, 'invalid-response');
      assert.equal(signInMessage(error), 'The sign-in service returned an incomplete response. Please try again later.');
    }
    for (const data of [{}, null, { success: false, token: 'fixture-session' }, { success: 'true', token: 'fixture-session' }]) {
      assert.ok(getWorkerLoginError({ ok: true, status: 200, data }) instanceof WorkerLoginError);
    }
  });

  it('keeps unexpected failures neutral instead of trusting raw error text', () => {
    const neutral = 'Sign-in could not be completed. Please try again later.';
    for (const error of [new Error('unauthorized password=fixture-secret'), getWorkerLoginError({ ok: false, status: 400, data: {} }), getWorkerLoginError(null)]) {
      assert.equal(signInMessage(error), neutral);
    }
    assert.equal(new WorkerLoginError('response', '502').status, null);
    assert.equal(new WorkerLoginError('response', 999).status, null);
  });

  it('preserves a successful sign-in when later connection or registration fails', () => {
    for (const error of [new WorkerLoginError('response', 502), new WorkerLoginError('network'), new Error('registration failed')]) {
      assert.equal(signInMessage(error, { loginEstablished: true }), 'Sign-in succeeded, but worker setup is incomplete. Retry connection when ready.');
    }
    assert.equal(signInMessage(new WorkerFetchTimeoutError(), { loginEstablished: true }), 'Sign-in succeeded, but worker setup timed out. Retry connection when ready.');
  });

  it('preserves non-login setup guidance', () => {
    assert.equal(getWorkerSetupErrorMessage(new WorkerLoginError('response', 502), { kind: 'restore' }), 'Your saved sign-in could not be restored. Try again, or sign in again.');
    // A setup step that names its own failure keeps its text, so the user sees the real cause.
    const named = Object.assign(new Error('x'), { uiMessage: { key: 'This computer app could not be reached. Make sure it is open and try again.' } });
    assert.equal(getWorkerSetupErrorMessage(named, { kind: 'restore' }), 'This computer app could not be reached. Make sure it is open and try again.');
    assert.equal(getWorkerSetupErrorMessage(named, { kind: 'profile' }), 'This computer app could not be reached. Make sure it is open and try again.');
    assert.equal(getWorkerSetupErrorMessage(new WorkerFetchTimeoutError(), { kind: 'profile' }), 'The Worker app did not respond in time. Make sure it is open, then try again.');
  });
});

describe('local Worker fetch deadlines', () => {
  it('times out a hanging fetch even when it ignores child abort', async () => {
    let childSignal;
    await assert.rejects(
      fetchWithDeadline(async (_url, options) => {
        childSignal = options.signal;
        return new Promise(() => {});
      }, '/api/login', { method: 'POST' }, { timeoutMs: 5 }),
      (error) => error instanceof WorkerFetchTimeoutError,
    );
    assert.equal(childSignal.aborted, true);
  });

  it('keeps the deadline active after headers while the response body stalls', async () => {
    let bodySignal;
    await assert.rejects(
      fetchWithDeadline(
        async () => ({ text: () => new Promise(() => {}) }),
        '/api/worker-info',
        {},
        {
          timeoutMs: 5,
          consumeResponse: async (response, signal) => {
            bodySignal = signal;
            return response.text();
          },
        },
      ),
      (error) => error instanceof WorkerFetchTimeoutError,
    );
    assert.equal(bodySignal.aborted, true);
  });

  it('cancels a stalled body when the owning attempt is cancelled', async () => {
    const parent = new AbortController();
    let bodySignal;
    let bodyStarted;
    const enteredBody = new Promise((resolve) => { bodyStarted = resolve; });
    const pending = fetchWithDeadline(
      async () => ({ status: 200 }),
      '/api/register-worker',
      { signal: parent.signal },
      {
        timeoutMs: 1_000,
        consumeResponse: (_response, signal) => {
          bodySignal = signal;
          bodyStarted();
          return new Promise(() => {});
        },
      },
    );
    await enteredBody;
    parent.abort();

    await assert.rejects(pending, (error) => error.name === 'AbortError');
    assert.equal(bodySignal.aborted, true);
  });

  it('distinguishes an owning attempt cancellation from its deadline', async () => {
    const parent = new AbortController();
    let childSignal;
    const pending = fetchWithDeadline(async (_url, options) => {
      childSignal = options.signal;
      return new Promise(() => {});
    }, '/api/register-worker', { signal: parent.signal }, { timeoutMs: 1_000 });
    await Promise.resolve();
    parent.abort();

    await assert.rejects(pending, (error) => error.name === 'AbortError');
    assert.equal(childSignal.aborted, true);
  });
});

describe('worker startup status', () => {
  it('publishes actual phases while polling and resolves as soon as ready', async () => {
    const statuses = [
      { state: 'initializing', phase: 'connecting', code: null },
      { state: 'initializing', phase: 'services', code: null },
      { state: 'ready', phase: 'ready', code: null },
    ];
    const updates = [];
    const result = await waitForWorkerStartup({
      readStatus: async () => statuses.shift(),
      onStatus: (status) => updates.push(status.phase),
      intervalMs: 0,
      timeoutMs: 100,
    });

    assert.deepEqual(updates, ['connecting', 'services', 'ready']);
    assert.deepEqual(result, { state: 'ready', phase: 'ready', code: null });
  });

  it('stops on terminal failure and only preserves a stable safe code', async () => {
    let calls = 0;
    await assert.rejects(
      waitForWorkerStartup({
        readStatus: async () => {
          calls += 1;
          return { state: 'failed', phase: 'services', code: 'worker_start_failed' };
        },
        intervalMs: 0,
        timeoutMs: 100,
      }),
      (error) => error instanceof WorkerStartupError
        && error.kind === 'failed'
        && error.code === 'worker_start_failed',
    );
    assert.equal(calls, 1);
    assert.deepEqual(
      normalizeWorkerStartupStatus({ state: 'failed', phase: 'services', code: 'password=secret' }),
      { state: 'failed', phase: 'services', code: null },
    );
  });

  it('treats a missing startup endpoint as an older ready worker', async () => {
    const readStatus = createWorkerStartupStatusReader({
      baseUrl: 'http://127.0.0.1:18080/',
      fetchImpl: async (url, options) => {
        assert.equal(url, 'http://127.0.0.1:18080/api/startup-status');
        assert.equal(options.method, 'GET');
        assert.equal(options.cache, 'no-store');
        return { status: 404, ok: false };
      },
    });

    assert.deepEqual(await readStatus(), {
      state: 'ready', phase: 'ready', code: null, legacy: true,
    });
  });

  it('uses a same-origin startup route when the configured base is root', async () => {
    const readStatus = createWorkerStartupStatusReader({
      baseUrl: '/',
      fetchImpl: async (url) => {
        assert.equal(url, '/api/startup-status');
        return { status: 200, ok: true, json: async () => ({ state: 'ready', phase: 'ready', code: null }) };
      },
    });

    assert.deepEqual(await readStatus(), { state: 'ready', phase: 'ready', code: null });
  });

  it('times out a delayed status read and aborts it', async () => {
    let receivedSignal;
    await assert.rejects(
      waitForWorkerStartup({
        readStatus: ({ signal }) => {
          receivedSignal = signal;
          return new Promise(() => {});
        },
        timeoutMs: 5,
        intervalMs: 0,
      }),
      (error) => error instanceof WorkerStartupError && error.kind === 'timeout',
    );
    assert.equal(receivedSignal.aborted, true);
  });

  it('cancels polling when its owning view is abandoned', async () => {
    const abortController = new AbortController();
    const result = waitForWorkerStartup({
      readStatus: async () => ({ state: 'initializing', phase: 'resources' }),
      intervalMs: 100,
      timeoutMs: 1_000,
      signal: abortController.signal,
    });
    abortController.abort();

    await assert.rejects(result, (error) => error.kind === 'aborted');
  });
});

describe('setup attempt ownership', () => {
  it('shares a single in-flight setup and invalidates stale session continuations', async () => {
    const controller = createSetupAttemptController();
    let resolveSetup;
    let calls = 0;
    let sessionToken = 'session-a';
    const isCurrentAttempt = () => true;
    const setup = () => controller.run(({ isCurrent }) => {
      calls += 1;
      return new Promise((resolve) => {
        resolveSetup = () => resolve(isCurrentSessionAttempt(isCurrent, () => sessionToken, 'session-a'));
      });
    });

    const first = setup();
    const second = setup();
    assert.equal(first, second);
    await Promise.resolve();
    assert.equal(calls, 1);

    assert.equal(isCurrentSessionAttempt(isCurrentAttempt, () => sessionToken, 'session-a'), true);
    sessionToken = 'session-b';
    assert.equal(isCurrentSessionAttempt(isCurrentAttempt, () => sessionToken, 'session-a'), false);
    resolveSetup();
    assert.equal(await first, false);
  });

  it('does not let an invalidated attempt continue', async () => {
    const controller = createSetupAttemptController();
    let continueAttempt;
    let didContinue = false;
    const pending = controller.run(({ isCurrent }) => new Promise((resolve) => {
      continueAttempt = () => {
        if (isCurrent()) didContinue = true;
        resolve();
      };
    }));

    await Promise.resolve();
    controller.invalidate();
    continueAttempt();
    await pending;
    assert.equal(didContinue, false);
  });
});

describe('browser authorization start', () => {
  it('accepts https URLs and plain http only for the local development hosts', () => {
    assert.equal(
      parseWebAuthorizationStart({
        success: true,
        message: 'Continue in the browser.',
        authorize_url: 'https://website.example/authorize?state=fixture-state',
      }),
      'https://website.example/authorize?state=fixture-state',
    );
    assert.equal(
      parseWebAuthorizationStart({ success: true, authorize_url: ' http://127.0.0.1:5173/authorize ' }),
      'http://127.0.0.1:5173/authorize',
    );
    assert.equal(
      parseWebAuthorizationStart({ success: true, authorize_url: 'http://localhost:5173/authorize' }),
      'http://localhost:5173/authorize',
    );
  });

  it('rejects other schemes, hosts, credentials, and malformed start responses', () => {
    const invalidPayloads = [
      null,
      'https://website.example/authorize',
      { success: false, authorize_url: 'https://website.example/authorize' },
      { success: true },
      { success: true, authorize_url: 42 },
      { success: true, authorize_url: 'javascript:alert(1)' },
      { success: true, authorize_url: 'ftp://website.example/authorize' },
      { success: true, authorize_url: 'http://website.example/authorize' },
      { success: true, authorize_url: 'http://localhost.example.com/authorize' },
      { success: true, authorize_url: 'https://user@website.example/authorize' },
      { success: true, authorize_url: 'https://website.example/authorize with spaces' },
      { success: true, authorize_url: 'https://website.example/\nauthorize' },
      { success: true, authorize_url: 'not a url' },
    ];
    for (const payload of invalidPayloads) {
      assert.throws(
        () => parseWebAuthorizationStart(payload),
        (error) => error instanceof WorkerLoginError && error.kind === 'authorization-start',
      );
    }
  });
});

describe('browser authorization status', () => {
  it('normalises each known state and keeps identity and token only when authorized', () => {
    assert.deepEqual(parseWebAuthorizationStatus({ success: true, state: 'idle' }), {
      state: 'idle', username: '', token: '', message: '',
    });
    assert.deepEqual(parseWebAuthorizationStatus({
      success: true, state: 'pending', username: 'alice', token: 'fixture-pending-token',
    }), {
      state: 'pending', username: '', token: '', message: '',
    });
    assert.deepEqual(parseWebAuthorizationStatus({
      success: true, state: 'authorized', username: ' alice ', token: ' fixture-session-token ',
    }), {
      state: 'authorized', username: 'alice', token: 'fixture-session-token', message: '',
    });
    assert.deepEqual(parseWebAuthorizationStatus({ success: true, state: 'failed', message: 'Access denied.' }), {
      state: 'failed', username: '', token: '', message: 'Access denied.',
    });
  });

  it('treats an unknown or missing state as a failed authorization with fixed safe text', () => {
    for (const payload of [{ state: 'expired' }, { state: '' }, { state: ['authorized'] }, {}, null, 'authorized']) {
      assert.deepEqual(parseWebAuthorizationStatus(payload), {
        state: 'failed',
        username: '',
        token: '',
        message: 'Browser authorization was cancelled or failed. Please try again.',
      });
    }
  });

  it('limits the length of a server message', () => {
    assert.equal(parseWebAuthorizationStatus({ state: 'failed', message: 'x'.repeat(500) }).message.length, 200);
  });
});

describe('browser authorization polling', () => {
  function createFakeClock() {
    let current = 0;
    const sleeps = [];
    return {
      sleeps,
      now: () => current,
      sleep: async (milliseconds) => {
        sleeps.push(milliseconds);
        current += milliseconds;
      },
    };
  }

  function scriptedStatusReader(responses) {
    const reads = [];
    return {
      reads,
      readStatus: async ({ signal }) => {
        reads.push(signal);
        const next = responses.shift();
        if (next instanceof Error) throw next;
        return next;
      },
    };
  }

  it('uses a 1.5 second poll interval and a 5 minute cap', () => {
    assert.equal(WEB_AUTHORIZATION_POLL_INTERVAL_MS, 1500);
    assert.equal(WEB_AUTHORIZATION_TIMEOUT_MS, 300000);
  });

  it('returns the token and username once the status is authorized after two pending reads', async () => {
    const clock = createFakeClock();
    const reader = scriptedStatusReader([
      { success: true, state: 'pending' },
      { success: true, state: 'pending' },
      { success: true, state: 'authorized', username: 'alice', token: 'fixture-session-token' },
    ]);
    const result = await pollWebAuthorization({
      readStatus: reader.readStatus,
      now: clock.now,
      sleep: clock.sleep,
      intervalMs: WEB_AUTHORIZATION_POLL_INTERVAL_MS,
      timeoutMs: WEB_AUTHORIZATION_TIMEOUT_MS,
    });

    assert.deepEqual(result, { token: 'fixture-session-token', username: 'alice' });
    assert.equal(reader.reads.length, 3);
    assert.deepEqual(clock.sleeps, [1500, 1500]);
  });

  it('keeps the token only from the authorized response', async () => {
    const clock = createFakeClock();
    const reader = scriptedStatusReader([
      { success: true, state: 'pending', token: 'fixture-pending-token', username: 'mallory' },
      { success: true, state: 'authorized', username: 'alice', token: 'fixture-session-token' },
    ]);
    const result = await pollWebAuthorization({ readStatus: reader.readStatus, now: clock.now, sleep: clock.sleep });

    assert.deepEqual(result, { token: 'fixture-session-token', username: 'alice' });
  });

  it('throws authorization-failed when the Worker reports failed or an unknown state', async () => {
    for (const response of [
      { success: true, state: 'failed', message: 'Access denied.' },
      { success: true, state: 'mystery' },
    ]) {
      const clock = createFakeClock();
      await assert.rejects(
        pollWebAuthorization({ readStatus: async () => response, now: clock.now, sleep: clock.sleep }),
        (error) => error instanceof WorkerLoginError && error.kind === 'authorization-failed',
      );
      assert.deepEqual(clock.sleeps, []);
    }
  });

  it('rejects an authorized response that lacks a token or username', async () => {
    for (const response of [
      { success: true, state: 'authorized', username: 'alice' },
      { success: true, state: 'authorized', token: 'fixture-session-token' },
      { success: true, state: 'authorized', username: 'alice', token: '   ' },
    ]) {
      const clock = createFakeClock();
      await assert.rejects(
        pollWebAuthorization({ readStatus: async () => response, now: clock.now, sleep: clock.sleep }),
        (error) => error instanceof WorkerLoginError && error.kind === 'invalid-response',
      );
    }
  });

  it('throws authorization-timeout at the overall cap and clamps the last wait to it', async () => {
    const clock = createFakeClock();
    let reads = 0;
    await assert.rejects(
      pollWebAuthorization({
        readStatus: async () => {
          reads += 1;
          return { success: true, state: 'pending' };
        },
        now: clock.now,
        sleep: clock.sleep,
        intervalMs: 1500,
        timeoutMs: 2000,
      }),
      (error) => error instanceof WorkerLoginError && error.kind === 'authorization-timeout',
    );
    assert.equal(reads, 3);
    assert.deepEqual(clock.sleeps, [1500, 500]);
  });

  it('retries a failed status read until the Worker answers', async () => {
    const clock = createFakeClock();
    const reader = scriptedStatusReader([
      new WorkerFetchTimeoutError(),
      new TypeError('fetch failed'),
      { success: true, state: 'authorized', username: 'alice', token: 'fixture-session-token' },
    ]);
    const result = await pollWebAuthorization({ readStatus: reader.readStatus, now: clock.now, sleep: clock.sleep });

    assert.deepEqual(result, { token: 'fixture-session-token', username: 'alice' });
    assert.equal(reader.reads.length, 3);
  });

  it('keeps retrying failing reads until the overall cap', async () => {
    const clock = createFakeClock();
    let reads = 0;
    await assert.rejects(
      pollWebAuthorization({
        readStatus: async () => {
          reads += 1;
          throw new Error('busy');
        },
        now: clock.now,
        sleep: clock.sleep,
        intervalMs: 1500,
        timeoutMs: 3000,
      }),
      (error) => error instanceof WorkerLoginError && error.kind === 'authorization-timeout',
    );
    assert.equal(reads, 3);
  });

  it('stops without another read when the owning attempt is cancelled during a wait', async () => {
    const controller = new AbortController();
    const clock = createFakeClock();
    let reads = 0;
    await assert.rejects(
      pollWebAuthorization({
        readStatus: async () => {
          reads += 1;
          return { success: true, state: 'pending' };
        },
        signal: controller.signal,
        now: clock.now,
        sleep: async (milliseconds) => {
          clock.sleeps.push(milliseconds);
          controller.abort();
        },
      }),
      (error) => error.name === 'AbortError',
    );
    assert.equal(reads, 1);
  });

  it('does not start a read when the signal is already aborted', async () => {
    const controller = new AbortController();
    controller.abort();
    let reads = 0;
    await assert.rejects(
      pollWebAuthorization({
        readStatus: async () => {
          reads += 1;
          return { success: true, state: 'pending' };
        },
        signal: controller.signal,
      }),
      (error) => error.name === 'AbortError',
    );
    assert.equal(reads, 0);
  });

  it('does not retry an abort error from the status read', async () => {
    const abortError = Object.assign(new Error('cancelled'), { name: 'AbortError' });
    let reads = 0;
    await assert.rejects(
      pollWebAuthorization({
        readStatus: async () => {
          reads += 1;
          throw abortError;
        },
        now: () => 0,
        sleep: async () => {},
      }),
      (error) => error === abortError,
    );
    assert.equal(reads, 1);
  });
});

describe('browser authorization failures', () => {
  it('maps each browser authorization error kind to user guidance', () => {
    const signInMessage = (error) => getWorkerSetupErrorMessage(error, { kind: 'login' });
    const startMessage = 'The browser sign-in could not be started. Make sure the Worker app is open, then try again.';
    assert.equal(signInMessage(new WorkerLoginError('authorization-start')), startMessage);
    assert.equal(signInMessage(new WorkerLoginError('authorization-start', 503)), startMessage);
    assert.equal(
      signInMessage(new WorkerLoginError('authorization-disabled', 503)),
      'Browser sign-in is not available on this Worker, because it is not connected to the Hivemind website.',
    );
    assert.equal(
      signInMessage(new WorkerLoginError('authorization-failed')),
      'Browser authorization was cancelled or failed. Please try again.',
    );
    assert.equal(
      signInMessage(new WorkerLoginError('authorization-timeout')),
      'Browser authorization timed out. Please try again.',
    );
  });
});
