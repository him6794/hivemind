// Rules for the browser sign-in that links the official site to a local app on the same computer:
// the Worker app or the Master app. The authorize page and the website backend both check these
// values, so the rules live here once.

// Each app listens on loopback only, so its callback is loopback too. The path is fixed, so the
// site never sends a code to any other address.
const CALLBACK_PATTERN = /^http:\/\/(127\.0\.0\.1|localhost):(\d{1,5})\/api\/auth\/callback$/;
const STATE_PATTERN = /^[A-Za-z0-9_-]{22,128}$/;
const CHALLENGE_PATTERN = /^[A-Za-z0-9_-]{43}$/;
const VERIFIER_PATTERN = /^[A-Za-z0-9_-]{43,128}$/;
const CODE_PATTERN = /^[A-Za-z0-9_-]{43,128}$/;

export function isValidWorkerRedirectUri(value) {
  if (typeof value !== 'string') return false;
  const match = CALLBACK_PATTERN.exec(value);
  if (!match) return false;
  const port = Number(match[2]);
  return Number.isInteger(port) && port >= 1 && port <= 65535 && String(port) === match[2];
}

export function isValidWorkerState(value) {
  return typeof value === 'string' && STATE_PATTERN.test(value);
}

export function isValidCodeChallenge(value) {
  return typeof value === 'string' && CHALLENGE_PATTERN.test(value);
}

export function isValidCodeVerifier(value) {
  return typeof value === 'string' && VERIFIER_PATTERN.test(value);
}

export function isValidAuthorizationCode(value) {
  return typeof value === 'string' && CODE_PATTERN.test(value);
}

/**
 * @typedef {{ ok: false } | { ok: true, redirectUri: string, state: string, codeChallenge: string }} WorkerAuthorizationQuery
 */

// Reads the authorize request from a query string. Returns ok: false when any value is missing
// or malformed, so the page can show one message for every bad link.
/**
 * @param {string} search
 * @returns {WorkerAuthorizationQuery}
 */
export function parseWorkerAuthorizationQuery(search) {
  const params = new URLSearchParams(search);
  const redirectUri = params.get('redirect_uri') ?? '';
  const state = params.get('state') ?? '';
  const codeChallenge = params.get('code_challenge') ?? '';
  if (!isValidWorkerRedirectUri(redirectUri) || !isValidWorkerState(state) || !isValidCodeChallenge(codeChallenge)) {
    return { ok: false };
  }
  return { ok: true, redirectUri, state, codeChallenge };
}

// Adds the given parameters to the Worker's callback address. The address must pass
// isValidWorkerRedirectUri, so this never builds a redirect to anywhere else.
export function buildWorkerCallbackUrl(redirectUri, params) {
  if (!isValidWorkerRedirectUri(redirectUri)) {
    throw new TypeError('redirect_uri is not the Worker callback address');
  }
  const url = new URL(redirectUri);
  for (const [name, value] of Object.entries(params)) {
    url.searchParams.set(name, String(value));
  }
  return url.toString();
}
