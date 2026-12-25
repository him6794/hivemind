/**
 * Helpers for the Master UI LLM Chat, Model Online Status dashboard,
 * routing header construction, SSE streaming parser, and OpenAI SDK snippets.
 */

import { errorMessage, localeError, message } from './locale.mjs';

// The model the chat starts with until the Master reports online models.
export const DEFAULT_LLM_MODEL = 'qwen2.5-7b-instruct-q4_k_m';

export function normalizeApiBaseUrl(origin) {
  const raw = String(origin ?? '').trim().replace(/\/+$/, '');
  if (!raw) return 'http://127.0.0.1:8080/v1';
  return raw.endsWith('/v1') ? raw : `${raw}/v1`;
}

export function buildLlmRoutingHeaders(options = {}) {
  const headers = {};
  const routeMode = String(options.routeMode ?? '').trim().toLowerCase();
  if (routeMode === 'manual' || routeMode === 'auto') {
    headers['X-Hivemind-Route-Mode'] = routeMode;
  }

  const targetWorker = String(options.targetWorker ?? '').trim();
  if (targetWorker) {
    headers['X-Hivemind-Target-Worker'] = targetWorker;
  }

  const targetWorkers = Array.isArray(options.targetWorkers)
    ? options.targetWorkers.map((w) => String(w).trim()).filter(Boolean)
    : String(options.targetWorkers ?? '')
        .split(',')
        .map((w) => w.trim())
        .filter(Boolean);
  if (targetWorkers.length > 0) {
    headers['X-Hivemind-Target-Workers'] = targetWorkers.join(',');
  }

  const deviceTag = String(options.deviceTag ?? '').trim();
  if (deviceTag) {
    headers['X-Hivemind-Device-Tag'] = deviceTag;
  }

  const hardware = String(options.hardware ?? '').trim().toLowerCase();
  if (hardware === 'gpu' || hardware === 'cpu' || hardware === 'npu') {
    headers['X-Hivemind-Hardware'] = hardware;
  }

  if (options.ownDevicesOnly === true) {
    headers['X-Hivemind-Own-Devices-Only'] = 'true';
  }

  const trustTier = String(options.trustTier ?? '').trim().toLowerCase();
  if (trustTier === 'tier0_private' || trustTier === 'tier1_public' || trustTier === 'tier2_tee') {
    headers['X-Hivemind-Trust-Tier'] = trustTier;
  }

  const overflowPolicy = String(options.overflowPolicy ?? '').trim().toLowerCase();
  if (overflowPolicy === 'strict_private' || overflowPolicy === 'prefer_private_then_public') {
    headers['X-Hivemind-Overflow-Policy'] = overflowPolicy;
  }

  return headers;
}

export function requiresPublicPrivacyWarning(options = {}) {
  if (options.ownDevicesOnly === true) return false;
  const tier = String(options.trustTier ?? 'tier1_public').trim().toLowerCase();
  const overflow = String(options.overflowPolicy ?? 'prefer_private_then_public').trim().toLowerCase();
  if (tier === 'tier0_private' && overflow === 'strict_private') {
    return false;
  }
  return tier !== 'tier2_tee';
}

export function parseSseChatChunk(rawLine) {
  const line = String(rawLine ?? '').trim();
  if (!line || line.startsWith(':') || !line.startsWith('data:')) {
    return null;
  }
  const payload = line.slice(5).trim();
  if (!payload) return null;
  if (payload === '[DONE]') {
    return { done: true };
  }
  try {
    const parsed = JSON.parse(payload);
    if (parsed.error) return { done: false, delta: '', error: llmStreamError(parsed.error) };
    const choice = Array.isArray(parsed.choices) ? parsed.choices[0] : null;
    const delta =
      choice?.delta?.content ??
      choice?.text ??
      choice?.message?.content ??
      '';
    return {
      done: false,
      id: parsed.id ?? null,
      model: parsed.model ?? null,
      delta: typeof delta === 'string' ? delta : '',
      finishReason: choice?.finish_reason ?? null,
      usage: parsed.usage ?? null,
      workerId: parsed.hivemind_worker_id ?? null,
      timing: parsed.hivemind_timing ?? null,
    };
  } catch {
    return null;
  }
}

// A failure the Master reports after the answer has started, when the HTTP status can no longer change.
function llmStreamError({ code, message: detail } = {}) {
  if (code === 'insufficient_quota') return localeError(NOT_ENOUGH_CPT);
  if (code === 'incomplete') return localeError(ANSWER_CUT_SHORT);
  return llmHttpError(0, detail);
}

export const ANSWER_CUT_SHORT = 'The answer ended before it was complete. Send the message again.';
const NOT_ENOUGH_CPT = 'Your CPT balance is too low for this request.';

function positiveNumber(value) {
  const number = Number(value);
  return Number.isFinite(number) && number > 0 ? number : null;
}

// What the chat shows under a finished answer, or null when the Master sent no figures.
export function answerStats({ usage, timing } = {}) {
  const tokens = positiveNumber(usage?.completion_tokens);
  const rate = positiveNumber(timing?.tokens_per_second);
  const firstMs = positiveNumber(timing?.time_to_first_token_ms);
  if (tokens === null && rate === null && firstMs === null) return null;
  return {
    tokens,
    rate: rate === null ? null : rate.toFixed(1),
    firstTokenSeconds: firstMs === null ? null : (firstMs / 1000).toFixed(1),
  };
}

/**
 * Splits the reasoning some models write first, inside <think> tags, from the answer after it.
 * `thinking` is true while the model has not finished reasoning.
 */
export function splitReasoning(text = '') {
  const opened = /^\s*<think>/.exec(text);
  if (!opened) return { reasoning: '', answer: text, thinking: false };
  const rest = text.slice(opened[0].length);
  const end = rest.indexOf('</think>');
  if (end < 0) return { reasoning: rest.trim(), answer: '', thinking: true };
  return {
    reasoning: rest.slice(0, end).trim(),
    answer: rest.slice(end + '</think>'.length).trimStart(),
    thinking: false,
  };
}

/** The turns sent to the model. Past reasoning is left out: it is not part of the conversation and costs input tokens. */
export function conversationTurns(messages = []) {
  return messages.map(({ role, content }) => ({
    role,
    content: role === 'assistant' ? splitReasoning(content).answer || content : content,
  }));
}

export function formatOpenAiSnippets({ baseUrl, apiKey, model } = {}) {
  const v1Url = normalizeApiBaseUrl(baseUrl);
  const key = String(apiKey ?? '').trim() || 'hmk_your_api_key_here';
  const modelId = String(model ?? '').trim() || DEFAULT_LLM_MODEL;

  const python = [
    'from openai import OpenAI',
    '',
    `client = OpenAI(base_url="${v1Url}", api_key="${key}")`,
    'stream = client.chat.completions.create(',
    `    model="${modelId}",`,
    '    messages=[{"role": "user", "content": "Hello from Hivemind!"}],',
    '    stream=True,',
    ')',
    'for chunk in stream:',
    '    print(chunk.choices[0].delta.content or "", end="", flush=True)',
  ].join('\n');

  const javascript = [
    'import OpenAI from "openai";',
    '',
    `const client = new OpenAI({ baseURL: "${v1Url}", apiKey: "${key}" });`,
    'const stream = await client.chat.completions.create({',
    `  model: "${modelId}",`,
    '  messages: [{ role: "user", content: "Hello from Hivemind!" }],',
    '  stream: true,',
    '});',
    'for await (const chunk of stream) {',
    '  process.stdout.write(chunk.choices[0]?.delta?.content ?? "");',
    '}',
  ].join('\n');

  const curl = [
    `curl -N ${v1Url}/chat/completions \\`,
    `  -H "Authorization: Bearer ${key}" \\`,
    '  -H "Content-Type: application/json" \\',
    `  -d '{"model":"${modelId}","messages":[{"role":"user","content":"Hello!"}],"stream":true}'`,
  ].join('\n');

  return { baseUrl: v1Url, python, javascript, curl };
}

// The output limit the chat asks for when the user has not chosen one: the Master's own default for a request
// that names no limit.
export const DEFAULT_MAX_TOKENS = 512;

// A count the Master reports as a positive whole number, or null. Zero means no Worker reported one.
function knownLimit(value) {
  const number = Number(value);
  return Number.isInteger(number) && number > 0 ? number : null;
}

// The max_tokens the chat sends: the user's choice or the default, never above the largest output the Workers
// serving the model can produce (their RAM or VRAM sets it). A model whose limit is unknown is not capped here.
export function effectiveMaxTokens(requested, model) {
  const asked = knownLimit(requested) ?? DEFAULT_MAX_TOKENS;
  const cap = knownLimit(model?.maxOutputTokens);
  return cap === null ? asked : Math.min(asked, cap);
}

// The model's name with its quantization version, so that two builds of one model can be told apart.
export function modelTitle(model) {
  return model.quantization ? `${model.id} · ${model.quantization}` : model.id;
}

export function summarizeOnlineModels(modelsPayload) {
  const list = Array.isArray(modelsPayload?.data)
    ? modelsPayload.data
    : Array.isArray(modelsPayload)
      ? modelsPayload
      : [];
  return list
    .map((item) => {
      const onlineWorkers = Number(item.online_workers ?? item.onlineWorkers ?? 0);
      return {
        id: String(item.id ?? item.model_id ?? ''),
        ownedBy: String(item.owned_by ?? 'hivemind'),
        onlineWorkers: Number.isFinite(onlineWorkers) ? onlineWorkers : 0,
        minVramMb: Number(item.min_vram_mb ?? item.minVramMb ?? 0) || 0,
        quantization: String(item.quantization ?? ''),
        artifactFormat: String(item.artifact_format ?? ''),
        contextLength: knownLimit(item.context_length),
        maxOutputTokens: knownLimit(item.max_output_tokens),
        status: onlineWorkers > 0 ? 'online' : 'offline',
      };
    })
    .filter((entry) => entry.id.length > 0)
    .sort((a, b) => b.onlineWorkers - a.onlineWorkers || a.id.localeCompare(b.id));
}

// Keeps the user's model. The first online model replaces only the built-in default, so a refresh
// never overwrites a model the user typed.
export function chooseSelectedModel(current, rows) {
  if (current !== DEFAULT_LLM_MODEL || rows.length === 0) return current;
  return rows.some((row) => row.id === current) ? current : rows[0].id;
}

// The chat's own failures from nodepool, as the Master passes them on. Each one is worded here with
// its likely causes, so that the message can be translated.
const KNOWN_CHAT_FAILURES = new Map([
  [
    'no eligible worker online for model',
    'No Worker that serves this model is online for your account right now. Its Worker may be offline, private to its owner, or still loading the model. Try again later, or choose another model.',
  ],
  ['all eligible workers are busy; try again shortly', 'Every Worker that serves this model is busy. Try again shortly.'],
]);

// An HTTP failure from the Master. A known chat failure is worded here; other server words are shown as
// they are; otherwise the message is worded here so that it can be translated.
export function llmHttpError(status, serverMessage = '') {
  if (status === 402) return localeError(NOT_ENOUGH_CPT);
  const detail = typeof serverMessage === 'string' ? serverMessage.trim() : '';
  if (detail) {
    const known = KNOWN_CHAT_FAILURES.get(detail);
    return known ? localeError(known) : new Error(detail);
  }
  if (status === 401) return localeError('Session expired. Please log in again.');
  if (status >= 500) return localeError('Server error ({status}). Please try again later.', { status });
  return localeError('The request failed (HTTP {status}).', { status });
}

// A failed request as a message the chat can translate. A fetch that never reached the Master
// rejects with a TypeError, whose browser wording is not shown.
export function llmFailure(error) {
  if (error instanceof TypeError && !error.uiMessage) {
    return message('Hivemind could not be reached. Check your connection and try again.');
  }
  return errorMessage(error, 'The request failed.');
}
