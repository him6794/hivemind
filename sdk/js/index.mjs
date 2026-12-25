/**
 * Zero-dependency JavaScript/TypeScript SDK for the Hivemind Master HTTP API.
 * Supports unified OpenAI-compatible LLM inference (sync + SSE streaming with
 * Auto/Manual/Private-Mesh routing headers), WASM/WASI tasks, and DAG pipelines.
 */

export class HivemindError extends Error {
  constructor(status, message, code = null) {
    super(status ? `${status}: ${message}` : message);
    this.name = 'HivemindError';
    this.status = status;
    this.code = code;
  }
}

/** A wait ended before the item reached a final state. The item itself is unchanged. */
export class WaitTimeout extends HivemindError {
  constructor(message) {
    super(0, message, 'wait_timeout');
    this.name = 'WaitTimeout';
  }
}

const FINAL_TASK_STATES = ['completed', 'failed', 'cancelled', 'timed_out', 'observed'];
const FINAL_JOB_STATES = ['completed', 'cancelled'];

function pause(milliseconds, signal) {
  return new Promise((resolve, reject) => {
    const stop = () => {
      clearTimeout(timer);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', stop);
      resolve();
    }, milliseconds);
    if (signal?.aborted) stop();
    else signal?.addEventListener('abort', stop, { once: true });
  });
}

export function buildRoutingHeaders(routing = {}) {
  const headers = {};
  if (!routing || typeof routing !== 'object') return headers;
  if (routing.mode) headers['X-Hivemind-Route-Mode'] = String(routing.mode);
  if (routing.targetWorker) headers['X-Hivemind-Target-Worker'] = String(routing.targetWorker);
  if (routing.deviceTag) headers['X-Hivemind-Device-Tag'] = String(routing.deviceTag);
  if (routing.hardware) headers['X-Hivemind-Hardware'] = String(routing.hardware);
  if (routing.ownDevicesOnly !== undefined) {
    headers['X-Hivemind-Own-Devices-Only'] = routing.ownDevicesOnly ? 'true' : 'false';
  }
  if (routing.trustTier) headers['X-Hivemind-Trust-Tier'] = String(routing.trustTier);
  if (routing.overflowPolicy) headers['X-Hivemind-Overflow-Policy'] = String(routing.overflowPolicy);
  if (Array.isArray(routing.targetWorkers) && routing.targetWorkers.length > 0) {
    headers['X-Hivemind-Target-Workers'] = routing.targetWorkers.join(',');
  }
  return headers;
}

export async function* parseSseStream(stream) {
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split(/\r?\n/);
      buffer = lines.pop() ?? '';
      for (const line of lines) {
        const trimmed = line.trim();
        if (!trimmed || !trimmed.startsWith('data:')) continue;
        const payload = trimmed.slice(5).trim();
        if (payload === '[DONE]') return;
        yield JSON.parse(payload);
      }
    }
    const tail = buffer.trim();
    if (tail.startsWith('data:')) {
      const payload = tail.slice(5).trim();
      if (payload && payload !== '[DONE]') yield JSON.parse(payload);
    }
  } finally {
    reader.releaseLock();
  }
}

export class HivemindClient {
  constructor(baseUrl, token, { fetchImpl = globalThis.fetch } = {}) {
    if (!baseUrl || typeof baseUrl !== 'string') {
      throw new HivemindError(0, 'baseUrl is required');
    }
    const resolved = String(token || '').trim();
    if (!resolved) {
      throw new HivemindError(0, 'token is required');
    }
    this.baseUrl = baseUrl.replace(/\/+$/, '');
    this._token = resolved;
    this._fetch = fetchImpl;
  }

  async _request(method, path, { body, extraHeaders = {} } = {}) {
    const headers = {
      Authorization: `Bearer ${this._token}`,
      Accept: 'application/json',
      ...extraHeaders,
    };
    const init = { method, headers };
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
    let res;
    let text;
    try {
      res = await this._fetch(`${this.baseUrl}${path}`, init);
      text = await res.text();
    } catch (error) {
      if (error?.name === 'AbortError') throw error;
      throw new HivemindError(0, `could not reach ${this.baseUrl}`, 'unreachable');
    }
    let data = {};
    if (text) {
      try {
        data = JSON.parse(text);
      } catch {
        data = {};
      }
    }
    if (!res.ok) {
      const msg = data?.error?.message || data?.message || res.statusText || 'request failed';
      const code = data?.error?.code || null;
      throw new HivemindError(res.status, msg, code);
    }
    return {
      data,
      headers: {
        privacy: res.headers.get('x-hivemind-data-privacy'),
        trustTier: res.headers.get('x-hivemind-trust-tier'),
        executionMode: res.headers.get('x-hivemind-execution-mode'),
        workerId: res.headers.get('x-hivemind-worker-id'),
      },
    };
  }

  async _open(url, init) {
    try {
      return await this._fetch(url, init);
    } catch (error) {
      if (error?.name === 'AbortError') throw error;
      throw new HivemindError(0, `could not reach ${this.baseUrl}`, 'unreachable');
    }
  }

  // Calls `read` until the item is in a final state. The item goes on while the Master or Nodepool cannot answer,
  // so the wait goes on too. The first read has to succeed: a wrong address is reported at once.
  async _wait(what, read, stateField, finalStates, { pollMs, timeoutMs, signal }) {
    const deadline = Date.now() + timeoutMs;
    let item;
    for (;;) {
      signal?.throwIfAborted();
      try {
        item = await read();
        const state = String(item[stateField] ?? '');
        if (finalStates.includes(state.toLowerCase())) return item;
        if (Date.now() >= deadline) throw new WaitTimeout(`${what} is still ${state} after ${timeoutMs / 1000} seconds`);
      } catch (error) {
        const temporary = error instanceof HivemindError && !(error instanceof WaitTimeout)
          && (error.status === 0 || error.status === 429 || error.status >= 500);
        if (!item || !temporary || Date.now() >= deadline) throw error;
      }
      await pause(pollMs, signal);
    }
  }

  // Tasks

  /** The task's record, or null when the account has no task with that id. */
  async getTask(taskId) {
    const { data } = await this._request('GET', `/api/tasks?task_ids=${encodeURIComponent(taskId)}`);
    return (data.tasks ?? []).find((task) => task.task_id === taskId) ?? null;
  }

  async cancelTask(taskId) {
    const { data } = await this._request('POST', `/api/tasks/${encodeURIComponent(taskId)}/stop`);
    return data;
  }

  /** Waits until the task ends and returns its record. An outage does not end the wait. */
  async waitForTask(taskId, { pollMs = 2000, timeoutMs = 3_600_000, signal } = {}) {
    return this._wait(`task ${taskId}`, async () => {
      const task = await this.getTask(taskId);
      if (!task) throw new HivemindError(404, `no task ${taskId}`);
      return task;
    }, 'status', FINAL_TASK_STATES, { pollMs, timeoutMs, signal });
  }

  // Unified OpenAI-compatible LLM endpoints

  async listModels() {
    const { data } = await this._request('GET', '/v1/models');
    return data.data ?? [];
  }

  async chatCompletions({ model, messages, maxTokens, temperature, topP, stop, routing } = {}) {
    const body = { model, messages, stream: false };
    if (maxTokens !== undefined) body.max_tokens = maxTokens;
    if (temperature !== undefined) body.temperature = temperature;
    if (topP !== undefined) body.top_p = topP;
    if (stop !== undefined) body.stop = stop;
    return this._request('POST', '/v1/chat/completions', {
      body,
      extraHeaders: buildRoutingHeaders(routing),
    });
  }

  async *streamChatCompletions({ model, messages, maxTokens, temperature, topP, stop, routing } = {}) {
    const body = { model, messages, stream: true };
    if (maxTokens !== undefined) body.max_tokens = maxTokens;
    if (temperature !== undefined) body.temperature = temperature;
    if (topP !== undefined) body.top_p = topP;
    if (stop !== undefined) body.stop = stop;

    const res = await this._open(`${this.baseUrl}/v1/chat/completions`, {
      method: 'POST',
      headers: {
        Authorization: `Bearer ${this._token}`,
        Accept: 'text/event-stream',
        'Content-Type': 'application/json',
        ...buildRoutingHeaders(routing),
      },
      body: JSON.stringify(body),
    });
    if (!res.ok) {
      const text = await res.text();
      let data = {};
      try {
        data = JSON.parse(text);
      } catch {
        data = {};
      }
      throw new HivemindError(
        res.status,
        data?.error?.message || data?.message || res.statusText || 'stream failed',
        data?.error?.code || null,
      );
    }
    yield* parseSseStream(res.body);
  }

  async completions({ model, prompt, maxTokens, temperature, routing } = {}) {
    const body = { model, prompt, stream: false };
    if (maxTokens !== undefined) body.max_tokens = maxTokens;
    if (temperature !== undefined) body.temperature = temperature;
    return this._request('POST', '/v1/completions', {
      body,
      extraHeaders: buildRoutingHeaders(routing),
    });
  }

  // A WebAssembly program built for wasm32-wasip1. It reads inputJson from standard input and prints its result.

  async submitWasmTask({
    taskId,
    wasmBase64,
    inputJson = '{}',
    maxCpt = 50,
  }) {
    const payload = {
      task_id: taskId,
      runtime: 'wasm-wasi-v1',
      task_source: wasmBase64,
      torrent: inputJson,
      max_cpt: maxCpt,
    };
    const { data } = await this._request('POST', '/api/tasks', { body: payload });
    return data;
  }

  // Server-side Jobs & DAG Pipeline Orchestration

  async createJob({ name = '', taskSource, inputs, perItemMaxCpt, jobMaxCpt, reduceSource }) {
    const body = {
      name,
      task_source: taskSource,
      inputs,
      per_item_max_cpt: perItemMaxCpt,
    };
    if (jobMaxCpt !== undefined) body.job_max_cpt = jobMaxCpt;
    if (reduceSource !== undefined) body.reduce_source = reduceSource;
    const { data } = await this._request('POST', '/api/jobs', { body });
    return data;
  }

  async getJob(jobId) {
    const { data } = await this._request('GET', `/api/jobs/${encodeURIComponent(jobId)}`);
    if (!data.job) throw new HivemindError(404, data.message || 'Job not found');
    return data.job;
  }

  /** One page of a job's items, with the total. */
  async listJobItems(jobId, { offset = 0, limit = 50 } = {}) {
    const { data } = await this._request('GET', `/api/jobs/${encodeURIComponent(jobId)}/items?offset=${offset}&limit=${limit}`);
    return data;
  }

  async cancelJob(jobId) {
    const { data } = await this._request('POST', `/api/jobs/${encodeURIComponent(jobId)}/cancel`);
    return data;
  }

  /** Waits until a job, or a pipeline by its id, ends and returns it. An outage does not end the wait. */
  async waitForJob(jobId, { pollMs = 5000, timeoutMs = 3_600_000, signal } = {}) {
    return this._wait(`job ${jobId}`, () => this.getJob(jobId), 'state', FINAL_JOB_STATES, { pollMs, timeoutMs, signal });
  }

  async createDagPipeline({ name, budgetCpt, nodes }) {
    const { data } = await this._request('POST', '/api/pipelines', {
      body: { name, budget_cpt: budgetCpt, nodes },
    });
    return data;
  }

  async getDagPipeline(pipelineId) {
    const { data } = await this._request('GET', `/api/pipelines/${encodeURIComponent(pipelineId)}`);
    return data;
  }

  async cancelDagPipeline(pipelineId) {
    const { data } = await this._request(
      'POST',
      `/api/pipelines/${encodeURIComponent(pipelineId)}/cancel`,
    );
    return data;
  }

  // Multi-device private mesh & public status

  async listDevices() {
    const { data } = await this._request('GET', '/api/devices');
    return data.devices ?? [];
  }

  async networkStatus() {
    const { data } = await this._request('GET', '/api/network/status');
    return data;
  }
}
