import test from 'node:test';
import assert from 'node:assert/strict';
import {
  ANSWER_CUT_SHORT,
  conversationTurns,
  splitReasoning,
  DEFAULT_LLM_MODEL,
  DEFAULT_MAX_TOKENS,
  answerStats,
  buildLlmRoutingHeaders,
  chooseSelectedModel,
  effectiveMaxTokens,
  formatOpenAiSnippets,
  llmFailure,
  llmHttpError,
  modelTitle,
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

test('a failure inside the stream is an error, not an empty chunk', () => {
  const failure = (error) => errorMessage(parseSseChatChunk(`data: ${JSON.stringify({ error })}`).error, '');
  assert.equal(t('en', failure({ code: 'incomplete', message: 'x' })), ANSWER_CUT_SHORT);
  assert.match(t('zh', failure({ code: 'insufficient_quota', message: 'x' })), /餘額不足/);
  assert.match(t('en', failure({ code: 'grpc_stream_error', message: 'all eligible workers are busy; try again shortly' })), /is busy/);
  assert.match(t('en', errorMessage(llmHttpError(402, 'insufficient CPT balance: 1'), '')), /balance is too low/);
});

test('answerStats shows only the figures the Master sent', () => {
  assert.equal(answerStats({}), null);
  assert.deepEqual(
    answerStats({ usage: { completion_tokens: 21 }, timing: { tokens_per_second: 10, time_to_first_token_ms: 4040 } }),
    { tokens: 21, rate: '10.0', firstTokenSeconds: '4.0' },
  );
  assert.deepEqual(
    answerStats({ usage: { completion_tokens: 1 }, timing: { tokens_per_second: null, time_to_first_token_ms: 90 } }),
    { tokens: 1, rate: null, firstTokenSeconds: '0.1' },
  );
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
  // A known chat failure says why it happened, in both languages. Other server words stay as they are.
  const offline = errorMessage(llmHttpError(503, 'no eligible worker online for model'));
  assert.match(t('en', offline), /No Worker that serves this model is online for your account/);
  assert.match(t('zh', offline), /可用的 Worker/);
  assert.equal(t('zh', errorMessage(llmHttpError(503, 'all eligible workers are busy; try again shortly'))), '此模型的所有 Worker 都忙碌中，請稍後再試。');
});

test('a request that never reaches the Master is reported in the console language', () => {
  const failure = llmFailure(new TypeError('Failed to fetch'));
  assert.equal(t('en', failure), 'Hivemind could not be reached. Check your connection and try again.');
  assert.equal(t('zh', failure), '無法連線至 Hivemind，請檢查網路後重試。');
  assert.equal(t('zh', llmFailure(llmHttpError(500))), '伺服器錯誤（500），請稍後重試。');
  assert.equal(t('zh', llmFailure(new Error('raw diagnostic'))), 'raw diagnostic');
});

test('summarizeOnlineModels keeps the quantization, context, and output limit a Worker reports', () => {
  const [known, unknown] = summarizeOnlineModels({
    data: [
      { id: 'qwen-7b', online_workers: 2, quantization: 'Q4_K_M', artifact_format: 'gguf', context_length: 32768, max_output_tokens: 4096 },
      { id: 'tiny', online_workers: 1, quantization: 'Q8_0', context_length: 0, max_output_tokens: 0 },
    ],
  });
  assert.deepEqual(
    [known.quantization, known.artifactFormat, known.contextLength, known.maxOutputTokens],
    ['Q4_K_M', 'gguf', 32768, 4096],
  );
  // Zero means no Worker reported a value, so the limit is unknown rather than zero.
  assert.deepEqual([unknown.contextLength, unknown.maxOutputTokens], [null, null]);
});

test('the output limit the chat sends is the choice or the default, and never above the model limit', () => {
  const capped = { maxOutputTokens: 1024 };
  assert.equal(DEFAULT_MAX_TOKENS, 512);
  assert.equal(effectiveMaxTokens('', capped), 512);
  assert.equal(effectiveMaxTokens('', { maxOutputTokens: 300 }), 300);
  assert.equal(effectiveMaxTokens('2048', capped), 1024);
  assert.equal(effectiveMaxTokens(256, capped), 256);
  // A model whose limit is unknown is not capped by the chat; the Worker still checks its own limit.
  assert.equal(effectiveMaxTokens('2048', { maxOutputTokens: null }), 2048);
  assert.equal(effectiveMaxTokens('', undefined), 512);
  for (const typed of ['0', '-5', '12.5', 'abc']) {
    assert.equal(effectiveMaxTokens(typed, capped), 512, `"${typed}" is not a token count`);
  }
});

test('a model is named with its quantization version when it has one', () => {
  assert.equal(modelTitle({ id: 'qwen-7b', quantization: 'Q4_K_M' }), 'qwen-7b · Q4_K_M');
  assert.equal(modelTitle({ id: 'qwen-7b', quantization: '' }), 'qwen-7b');
});

test('example code never carries the signed-in session token', async () => {
  const fs = await import('node:fs');
  const panel = fs.readFileSync(new URL('./LlmChatPanel.jsx', import.meta.url), 'utf8');
  assert.doesNotMatch(panel, /formatOpenAiSnippets\(\{[^}]*apiKey:\s*token/);
});

test('reasoning is split from the answer, also while it is still being written', () => {
  assert.deepEqual(splitReasoning('<think>\nhm\n</think>\n\nYes'), { reasoning: 'hm', answer: 'Yes', thinking: false });
  assert.deepEqual(splitReasoning('<think>\nhm'), { reasoning: 'hm', answer: '', thinking: true });
  // Tags later in the text are part of the answer.
  assert.equal(splitReasoning('Use <think> tags').answer, 'Use <think> tags');
  assert.deepEqual(splitReasoning(''), { reasoning: '', answer: '', thinking: false });
});

test('past reasoning is not sent back to the model', () => {
  const turns = conversationTurns([
    { role: 'user', content: '<think>mine</think>' },
    { role: 'assistant', content: '<think>hm</think>Yes', stats: {} },
    { role: 'assistant', content: '<think>cut off' },
  ]);
  assert.deepEqual(turns, [
    { role: 'user', content: '<think>mine</think>' },
    { role: 'assistant', content: 'Yes' },
    { role: 'assistant', content: '<think>cut off' },
  ]);
});
