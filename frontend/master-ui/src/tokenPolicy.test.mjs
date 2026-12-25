import test from 'node:test';
import assert from 'node:assert/strict';
import { tokenState, buildTokenRequest } from './tokenPolicy.mjs';

test('a revoked token is revoked even after it expires', () => {
  const now = Date.parse('2026-12-24T00:00:00Z');
  assert.equal(tokenState({ revoked_at: '2026-01-01T00:00:00Z', expires_at: '2025-01-01T00:00:00Z' }, now), 'revoked');
  assert.equal(tokenState({ revoked_at: '', expires_at: '2026-01-01T00:00:00Z' }, now), 'expired');
  assert.equal(tokenState({ revoked_at: '', expires_at: '2027-01-01T00:00:00Z' }, now), 'active');
});

test('a token needs a name; days are optional whole numbers', () => {
  assert.deepEqual(buildTokenRequest({ name: ' ci ', days: '' }).body, { name: 'ci' });
  assert.deepEqual(buildTokenRequest({ name: 'ci', days: '30' }).body, { name: 'ci', expires_in_days: 30 });
  for (const bad of [{ name: ' ', days: '' }, { name: 'ci', days: '0' }, { name: 'ci', days: 'x' }]) {
    assert.ok(buildTokenRequest(bad).error);
  }
});
