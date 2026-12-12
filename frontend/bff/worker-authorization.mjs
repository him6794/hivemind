// One-time codes for signing in a local app on this computer: the Worker app or the Master app. The
// authorize page turns a signed-in session into a code. The app then sends the code, together with the
// verifier that only the app knows, to its own exchange route, and receives the token. The token never
// goes through the browser's address bar, and the code is useless without the verifier. A code is bound
// to the app it was issued for, so a Worker code cannot be redeemed at the Master's route.
//
// Codes live in this process for a short time and work once. A restart clears them, which only
// means the app starts the sign-in again.
import { createHash, randomBytes, timingSafeEqual } from 'node:crypto';

export const WORKER_CODE_TTL_MS = 60 * 1000;
export const WORKER_CODE_LIMIT = 500;
// The local apps that can sign in through the website.
export const LOCAL_APP_CLIENTS = Object.freeze(['worker', 'master']);

function sameText(left, right) {
  const a = Buffer.from(left);
  const b = Buffer.from(right);
  return a.length === b.length && timingSafeEqual(a, b);
}

export function createWorkerAuthorizationStore({
  now = () => Date.now(),
  random = randomBytes,
  ttlMs = WORKER_CODE_TTL_MS,
  limit = WORKER_CODE_LIMIT,
} = {}) {
  const codes = new Map();

  function sweep(time) {
    for (const [code, entry] of codes) {
      if (entry.expiresAt <= time) codes.delete(code);
    }
  }

  return {
    // Creates a code for a session token and the app it is for. Returns null when too many codes are
    // waiting to be redeemed.
    issue({ token, username, codeChallenge, client }) {
      if (!LOCAL_APP_CLIENTS.includes(client)) throw new TypeError('client must name a local app');
      const time = now();
      sweep(time);
      if (codes.size >= limit) return null;
      const code = random(32).toString('base64url');
      codes.set(code, { token, username, codeChallenge, client, expiresAt: time + ttlMs });
      return { code };
    },

    // Returns the token and account name when the app and the verifier both match. The code is removed
    // on every attempt, so a wrong app or a wrong verifier also uses it up.
    redeem({ code, codeVerifier, client }) {
      const entry = codes.get(code);
      codes.delete(code);
      if (!entry) return null;
      if (entry.client !== client) return null;
      if (entry.expiresAt <= now()) return null;
      const challenge = createHash('sha256').update(codeVerifier).digest('base64url');
      if (!sameText(challenge, entry.codeChallenge)) return null;
      return { token: entry.token, username: entry.username };
    },

    size() {
      return codes.size;
    },
  };
}
