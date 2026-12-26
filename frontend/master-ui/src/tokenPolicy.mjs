import { message } from './locale.mjs';

export function tokenState(token, now = Date.now()) {
  if (token.revoked_at) return 'revoked';
  const expires = Date.parse(token.expires_at);
  return Number.isFinite(expires) && expires <= now ? 'expired' : 'active';
}

export function buildTokenRequest({ name, days }) {
  if (!name.trim()) return { error: message('Enter a name for the token.') };
  const body = { name: name.trim() };
  if (String(days).trim()) {
    const value = Number(days);
    if (!Number.isSafeInteger(value) || value <= 0) {
      return { error: message('Days must be a whole number above zero.') };
    }
    body.expires_in_days = value;
  }
  return { body };
}
