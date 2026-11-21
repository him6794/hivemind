import test from 'node:test';
import assert from 'node:assert/strict';
import {
  DEFAULT_LLM_MODEL,
  buildLlmRoutingHeaders,
  chooseSelectedModel,
  formatOpenAiSnippets,
  llmFailure,
  llmHttpError,
  normalizeApiBaseUrl,
  parseSseChatChunk,
  requiresPublicPrivacyWarning,
  summarizeOnlineModels,
} from './llmChatPolicy.mjs';
import { errorMessage, t } from './locale.mjs';

test('normalizeApiBaseUrl appends /v1 once', () => {
  assert.equal(normalizeApiBaseUrl('http://localhost:8080'), 'http://localhost:8080/v1');
  assert.equal(normalizeApiBaseUrl('http://localhost:8080/v1/'), 'http://localhost:8080/v1');
  assert.equal(normalizeApiBaseUrl(''), 'http://127.0.0.1:8080/v1');
});

test('buildLlmRoutingHeaders emits only populated X-Hivemind-* headers', () => {
  const headers = buildLlmRoutingHeaders({
    routeMode: 'manual',
    targetWorker: 'worker-gpu-1',
    targetWorkers: ['worker-a', 'worker-b'],
    deviceTag: 'studio-mac',
    hardware: 'gpu',
    ownDevicesOnly: true,
    trustTier: 'tier0_private',
    overflowPolicy: 'strict_private',
  });
  assert.deepEqual(headers, {
    'X-Hivemind-Route-Mode': 'manual',
    'X-Hivemind-Target-Worker': 'worker-gpu-1',
    'X-Hivemind-Target-Workers': 'worker-a,worker-b',
    'X-Hivemind-Device-Tag': 'studio-mac',
    'X-Hivemind-Hardware': 'gpu',
    'X-Hivemind-Own-Devices-Only': 'true',
    'X-Hivemind-Trust-Tier': 'tier0_private',
    'X-Hivemind-Overflow-Policy': 'strict_private',
  });

  assert.deepEqual(buildLlmRoutingHeaders({}), {});
});

test('requiresPublicPrivacyWarning warns whenever public pool can be used', () => {
  assert.equal(requiresPublicPrivacyWarning({ trustTier: 'tier1_public' }), true);
  assert.equal(
    requiresPublicPrivacyWarning({ trustTier: 'tier0_private', overflowPolicy: 'prefer_private_then_public' }),
    true,
  );
  assert.equal(
    requiresPublicPrivacyWarning({ trustTier: 'tier0_private', overflowPolicy: 'strict_private' }),
    false,
  );
  assert.equal(requiresPublicPrivacyWarning({ ownDevicesOnly: true }), false);
  assert.equal(requiresPublicPrivacyWarning({ trustTier: 'tier2_tee' }), false);
});

test('parseSseChatChunk handles deltas, [DONE], and comments', () => {
  assert.equal(parseSseChatChunk(': keepalive'), null);
  assert.deepEqual(parseSseChatChunk('data: [DONE]'), { done: true });

  const chunk = parseSseChatChunk(
    'data: {"id":"cmpl-1","model":"qwen2.5-7b","choices":[{"delta":{"content":"Hello"},"finish_reason":null}]}',
  );
  assert.equal(chunk.done, false);
  assert.equal(chunk.delta, 'Hello');
  assert.equal(chunk.model, 'qwen2.5-7b');
  assert.equal(chunk.finishReason, null);
});

test('formatOpenAiSnippets includes baseUrl, key, and model', () => {
  const snippets = formatOpenAiSnippets({
    baseUrl: 'http://127.0.0.1:8080',
    apiKey: 'hmk_secret123',
    model: 'llama-3.1-8b-q4_k_m',
  });
  assert.equal(snippets.baseUrl, 'http://127.0.0.1:8080/v1');
  assert.match(snippets.python, /hmk_secret123/);
  assert.match(snippets.python, /llama-3\.1-8b-q4_k_m/);
  assert.match(snippets.javascript, /http:\/\/127\.0\.0\.1:8080\/v1/);
  assert.match(snippets.curl, /Authorization: Bearer hmk_secret123/);
});

test('summarizeOnlineModels sorts online models first', () => {
  const rows = summarizeOnlineModels({
    data: [
      { id: 'model-b', online_workers: 0 },
      { id: 'model-a', online_workers: 4, min_vram_mb: 6144 },
      { id: 'model-c', online_workers: 2, min_vram_mb: 4096 },
    ],
  });
  assert.deepEqual(
    rows.map((r) => [r.id, r.onlineWorkers, r.status]),
    [
      ['model-a', 4, 'online'],
      ['model-c', 2, 'online'],
      ['model-b', 0, 'offline'],
    ],
  );
});

test('the chat keeps a model the user typed and moves off the default only onto an online model', () => {
  const rows = [{ id: 'llama-3.1-8b-q4_k_m' }];
  assert.equal(chooseSelectedModel(DEFAULT_LLM_MODEL, rows), 'llama-3.1-8b-q4_k_m');
  assert.equal(chooseSelectedModel(DEFAULT_LLM_MODEL, [{ id: DEFAULT_LLM_MODEL }, ...rows]), DEFAULT_LLM_MODEL);
  assert.equal(chooseSelectedModel('my-typed-model', rows), 'my-typed-model');
  assert.equal(chooseSelectedModel(DEFAULT_LLM_MODEL, []), DEFAULT_LLM_MODEL);
});

test('HTTP failures keep the Master words and translate the rest', () => {
  assert.equal(t('zh', errorMessage(llmHttpError(401))), '登入已逾時，請重新登入。');
  assert.equal(t('zh', errorMessage(llmHttpError(503))), '伺服器錯誤（503），請稍後重試。');
  assert.equal(t('zh', errorMessage(llmHttpError(404))), '請求失敗（HTTP 404）。');
  assert.equal(t('en', errorMessage(llmHttpError(404))), 'The request failed (HTTP 404).');
  assert.equal(t('zh', errorMessage(llmHttpError(400, 'model not found'))), 'model not found');
});

test('a request that never reaches the Master is reported in the console language', () => {
  const failure = llmFailure(new TypeError('Failed to fetch'));
  assert.equal(t('en', failure), 'Hivemind could not be reached. Check your connection and try again.');
  assert.equal(t('zh', failure), '無法連線至 Hivemind，請檢查網路後重試。');
  assert.equal(t('zh', llmFailure(llmHttpError(500))), '伺服器錯誤（500），請稍後重試。');
  assert.equal(t('zh', llmFailure(new Error('raw diagnostic'))), 'raw diagnostic');
});
