// Browser sign-in for the Master console. The console asks its own control API to start an attempt,
// opens the Hivemind website page it returns, and polls until the website has authorized this console.
// The account token is read only from an authorized response, and it never comes from a URL.
import { localeError } from './locale.mjs';

export const MASTER_SIGN_IN_POLL_INTERVAL_MS = 1500;
// The same lifetime as the attempt on the server (five minutes).
export const MASTER_SIGN_IN_TIMEOUT_MS = 5 * 60 * 1000;
// The code the control API sends when this Master is not connected to the website.
export const WEBSITE_SIGN_IN_DISABLED_CODE = 'website_sign_in_disabled';

const STATES = new Set(['idle', 'pending', 'authorized', 'failed']);

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function cleanText(value) {
  return typeof value === 'string' ? value.trim() : '';
}

function abortError() {
  const error = new Error('Request cancelled');
  error.name = 'AbortError';
  return error;
}

// The page opened for sign-in must be the website's own page: https, or plain http on this computer
// for local development. An address that carries credentials is refused.
export function isSafeSignInUrl(value) {
  let url;
  try {
    url = new URL(value);
  } catch {
    return false;
  }
  if (!url.hostname || url.username || url.password) return false;
  if (url.protocol === 'https:') return true;
  return url.protocol === 'http:' && (url.hostname === '127.0.0.1' || url.hostname === 'localhost');
}

// Returns the authorize address from a successful start response. Anything else is refused.
export function parseMasterSignInStart(payload) {
  const source = isPlainObject(payload) ? payload : {};
  const candidate = cleanText(source.authorize_url);
  if (source.success !== true || !isSafeSignInUrl(candidate)) {
    throw localeError('Sign-in could not be started. Try again.');
  }
  return new URL(candidate).href;
}

// Only an authorized response carries the identity and the token, so no other state can pass them
// into the UI or into storage.
export function parseMasterSignInStatus(payload) {
  const source = isPlainObject(payload) ? payload : {};
  if (!STATES.has(source.state)) return { state: 'failed', username: '', token: '' };
  const authorized = source.state === 'authorized';
  return {
    state: source.state,
    username: authorized ? cleanText(source.username) : '',
    token: authorized ? cleanText(source.token) : '',
  };
}

function waitBetweenPolls(milliseconds, signal) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(abortError());
      return;
    }
    let timer;
    const abort = () => {
      clearTimeout(timer);
      reject(abortError());
    };
    timer = setTimeout(() => {
      signal?.removeEventListener('abort', abort);
      resolve();
    }, milliseconds);
    signal?.addEventListener('abort', abort, { once: true });
  });
}

// Polls until the website authorizes the console, and returns { token, username }. A failed or
// cancelled attempt throws. A failed read is retried until the overall timeout.
export async function pollMasterSignIn({
  readStatus,
  signal,
  now = Date.now,
  sleep = waitBetweenPolls,
  intervalMs = MASTER_SIGN_IN_POLL_INTERVAL_MS,
  timeoutMs = MASTER_SIGN_IN_TIMEOUT_MS,
} = {}) {
  if (typeof readStatus !== 'function') throw new Error('A sign-in status reader is required');
  const deadline = now() + Math.max(0, timeoutMs);

  for (;;) {
    if (signal?.aborted) throw abortError();
    let status = null;
    try {
      status = parseMasterSignInStatus(await readStatus({ signal }));
    } catch (error) {
      if (signal?.aborted || error?.name === 'AbortError') throw abortError();
      // The control API can be briefly busy, so a failed read is retried until the cap.
    }

    if (status?.state === 'authorized') {
      if (!status.token || !status.username) throw localeError('Sign-in response was incomplete.');
      return { token: status.token, username: status.username };
    }
    if (status?.state === 'failed') throw localeError('Sign-in was not completed on the Hivemind website.');

    const remaining = deadline - now();
    if (remaining <= 0) throw localeError('Sign-in timed out. Please try again.');
    await sleep(Math.min(Math.max(0, intervalMs), remaining), signal);
  }
}
