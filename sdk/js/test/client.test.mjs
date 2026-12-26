import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { HivemindClient, HivemindError, WaitTimeout, buildRoutingHeaders } from '../index.mjs';

test('buildRoutingHeaders maps private mesh and distributed routing options', () => {
  const headers = buildRoutingHeaders({
    mode: 'distributed',
    targetWorkers: ['pc-1', 'tablet-2'],
    ownDevicesOnly: true,
    trustTier: 'tier0_private',
    overflowPolicy: 'strict_private',
    hardware: 'gpu',
  });
  assert.equal(headers['X-Hivemind-Route-Mode'], 'distributed');
  assert.equal(headers['X-Hivemind-Target-Workers'], 'pc-1,tablet-2');
  assert.equal(headers['X-Hivemind-Own-Devices-Only'], 'true');
  assert.equal(headers['X-Hivemind-Trust-Tier'], 'tier0_private');
  assert.equal(headers['X-Hivemind-Overflow-Policy'], 'strict_private');
  assert.equal(headers['X-Hivemind-Hardware'], 'gpu');
});

test('HivemindClient handles OpenAI chat, SSE streaming, WASM tasks, and DAG pipelines', async () => {
  const received = [];
  const server = http.createServer((req, res) => {
    let raw = '';
    req.on('data', (chunk) => {
      raw += chunk;
    });
    req.on('end', () => {
      const body = raw ? JSON.parse(raw) : null;
      received.push({ method: req.method, url: req.url, headers: req.headers, body });

      if (req.method === 'GET' && req.url === '/v1/models') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ object: 'list', data: [{ id: 'qwen2.5-7b-q4', object: 'model' }] }));
        return;
      }
      if (req.method === 'POST' && req.url === '/v1/chat/completions' && body?.stream) {
        res.writeHead(200, {
          'Content-Type': 'text/event-stream',
          'X-Hivemind-Data-Privacy': 'private-tier0',
        });
        res.write('data: {"choices":[{"delta":{"content":"Hello"}}]}\n\n');
        res.write('data: {"choices":[{"delta":{"content":" world"}}]}\n\n');
        res.write('data: [DONE]\n\n');
        res.end();
        return;
      }
      if (req.method === 'POST' && req.url === '/v1/chat/completions') {
        res.writeHead(200, {
          'Content-Type': 'application/json',
          'X-Hivemind-Data-Privacy': 'public-unencrypted-to-worker',
          'X-Hivemind-Trust-Tier': 'tier1_public',
        });
        res.end(JSON.stringify({ id: 'chatcmpl-1', choices: [{ message: { role: 'assistant', content: 'Hi' } }] }));
        return;
      }
      if (req.method === 'POST' && req.url === '/api/tasks') {
        res.writeHead(201, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ success: true, task_id: body.task_id }));
        return;
      }
      if (req.method === 'POST' && req.url === '/api/pipelines') {
        res.writeHead(201, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ success: true, pipeline_id: 'dag-1' }));
        return;
      }
      res.writeHead(401, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ error: { message: 'Invalid API key', code: 'invalid_api_key' } }));
    });
  });

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const client = new HivemindClient(`http://127.0.0.1:${port}`, 'hmk_test_token');

  try {
    const models = await client.listModels();
    assert.equal(models[0].id, 'qwen2.5-7b-q4');

    const chat = await client.chatCompletions({
      model: 'qwen2.5-7b-q4',
      messages: [{ role: 'user', content: 'hi' }],
      routing: { mode: 'auto', trustTier: 'tier1_public' },
    });
    assert.equal(chat.data.id, 'chatcmpl-1');
    assert.equal(chat.headers.privacy, 'public-unencrypted-to-worker');

    let streamed = '';
    for await (const chunk of client.streamChatCompletions({
      model: 'qwen2.5-7b-q4',
      messages: [{ role: 'user', content: 'stream' }],
      routing: { ownDevicesOnly: true },
    })) {
      streamed += chunk.choices?.[0]?.delta?.content ?? '';
    }
    assert.equal(streamed, 'Hello world');

    const wasm = await client.submitWasmTask({
      taskId: 'wasm-1',
      wasmBase64: 'AGFzbQEAAAA=',
      inputJson: '[1]',
    });
    assert.equal(wasm.task_id, 'wasm-1');

    const dag = await client.createDagPipeline({
      name: 'map-reduce',
      budgetCpt: 200,
      nodes: [{ id: 'map-1', depends_on: [] }, { id: 'reduce', depends_on: ['map-1'] }],
    });
    assert.equal(dag.pipeline_id, 'dag-1');

    await assert.rejects(
      () => client.networkStatus(),
      (err) => err instanceof HivemindError && err.status === 401 && err.code === 'invalid_api_key',
    );
  } finally {
    server.close();
  }
});

test('a wait outlasts an outage but not a refusal, a wrong address or its time', async () => {
  const task = (status) => [200, { tasks: [{ task_id: 't1', status }] }];
  const clientFor = (...answers) => new HivemindClient('http://master.test', 'token', {
    fetchImpl: async () => {
      const answer = answers.length > 1 ? answers.shift() : answers[0];
      if (answer === 'down') throw new TypeError('fetch failed');
      return new Response(JSON.stringify(answer[1]), { status: answer[0] });
    },
  });
  const quick = { pollMs: 1 };
  const done = await clientFor(task('RUNNING'), 'down', [503, {}], [429, {}], task('COMPLETED')).waitForTask('t1', quick);
  assert.equal(done.status, 'COMPLETED');
  await assert.rejects(clientFor(task('RUNNING'), [401, {}]).waitForTask('t1', quick), { status: 401 });
  await assert.rejects(clientFor('down').waitForTask('t1', quick), { status: 0, code: 'unreachable' });
  await assert.rejects(clientFor([200, { tasks: [] }]).waitForTask('t1', quick), { status: 404 });
  await assert.rejects(clientFor(task('RUNNING')).waitForTask('t1', { pollMs: 1, timeoutMs: 20 }), WaitTimeout);
  await assert.rejects(clientFor(task('RUNNING'), 'down').waitForTask('t1', { pollMs: 1, timeoutMs: 20 }), { status: 0 });
  await assert.rejects(
    clientFor(task('RUNNING')).waitForTask('t1', { pollMs: 60_000, signal: AbortSignal.timeout(20) }),
    { name: 'TimeoutError' },
  );
  const job = await clientFor([200, { job: { state: 'running' } }], [200, { job: { state: 'completed' } }]).waitForJob('j', quick);
  assert.equal(job.state, 'completed');
});

async function withServer(handle, use) {
  const server = http.createServer((req, res) => {
    let raw = '';
    req.on('data', (chunk) => { raw += chunk; });
    req.on('end', () => handle(req, res, raw ? JSON.parse(raw) : undefined));
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  try {
    await use(`http://127.0.0.1:${server.address().port}`);
  } finally {
    server.closeAllConnections();
    server.close();
  }
}

const question = { model: 'm', messages: [{ role: 'user', content: 'hi' }] };
const event = (value) => `data: ${typeof value === 'string' ? value : JSON.stringify(value)}\n\n`;

test('an answer that breaks off throws after the text that arrived', async () => {
  const endings = [
    [(res) => res.end(event({ error: { message: 'gone', code: 'incomplete' } })), { status: 502, code: 'incomplete' }],
    [(res) => res.end(event({ error: { message: 'no CPT', code: 'insufficient_quota' } })), { status: 402 }],
    [(res) => res.end(), { status: 0, code: 'incomplete' }],
    [(res) => res.destroy(), { status: 0, code: 'incomplete' }],
    [(res) => res.end(event('not json')), { status: 502, code: 'invalid_response' }],
  ];
  for (const [finish, expected] of endings) {
    await withServer((req, res) => {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      res.write(event({ text: 'a' }), () => setTimeout(() => finish(res), 20));
    }, async (url) => {
      const seen = [];
      await assert.rejects(async () => {
        for await (const chunk of new HivemindClient(url, 't').streamChatCompletions(question)) seen.push(chunk.text);
      }, { name: 'HivemindError', ...expected });
      assert.deepEqual(seen, ['a']);
    });
  }
});

test('leaving the loop or aborting closes the connection, so the model stops', async () => {
  let closed;
  await withServer((req, res) => {
    closed = new Promise((resolve) => { res.on('close', resolve); });
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    res.write(event({ text: 'a' }));
  }, async (url) => {
    const client = new HivemindClient(url, 't');
    for await (const chunk of client.streamChatCompletions(question)) {
      assert.equal(chunk.text, 'a');
      break;
    }
    await closed;
    const stop = new AbortController();
    await assert.rejects(async () => {
      for await (const _ of client.streamChatCompletions({ ...question, signal: stop.signal })) stop.abort();
    }, { name: 'AbortError' });
    await closed;
  });
});

test('tasks, job pages, sign-in and tokens send what the Master expects', async () => {
  const calls = [];
  await withServer((req, res, body) => {
    calls.push([req.method, req.url, req.headers.authorization, body]);
    const items = Array.from({ length: 5 }, (_, index) => ({ index }));
    const offset = Number(new URL(req.url, 'http://x').searchParams.get('offset'));
    const answer = {
      '/api/login': body?.password === 'right' ? { token: 'session' } : null,
      '/api/tasks/dry-run': { success: false, error: 'line 1' },
      '/api/tasks/a%2Fb/log': { log: 'out' },
      '/api/jobs/j/items': { items: items.slice(offset, offset + 2), total: 5 },
      '/api/tokens': req.method === 'GET' ? { tokens: [{ token_id: 'x' }] } : { api_token: 'hmk' },
    };
    const found = Object.hasOwn(answer, req.url.split('?')[0]) ? answer[req.url.split('?')[0]] : {};
    res.writeHead(found ? 200 : 401, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify(found ?? { message: 'Invalid credentials' }));
  }, async (url) => {
    await assert.rejects(HivemindClient.login(url, 'ann', 'wrong'), { status: 401, message: /Invalid credentials/ });
    const client = await HivemindClient.login(url, 'ann', 'right');
    assert.equal(calls[1][2], undefined);
    assert.equal((await client.dryRun({ taskSource: 's', replicas: 3 })).error, 'line 1');
    await client.submitTask({ taskId: 't', taskSource: 's', maxCpt: 9, replicas: 3 });
    assert.deepEqual(calls.at(-1), ['POST', '/api/tasks', 'Bearer session', {
      task_id: 't', runtime: 'hcode', task_source: 's', torrent: '{}', max_cpt: 9,
      managed_replica_count: 3, managed_quorum: 2,
    }]);
    assert.equal(await client.taskLog('a/b'), 'out');
    const seen = [];
    for await (const item of client.iterJobItems('j', { pageSize: 2 })) seen.push(item.index);
    assert.deepEqual(seen, [0, 1, 2, 3, 4]);
    assert.equal((await client.createToken('ci', { expiresInDays: 7 })).api_token, 'hmk');
    assert.deepEqual(calls.at(-1)[3], { name: 'ci', expires_in_days: 7 });
    assert.equal((await client.listTokens())[0].token_id, 'x');
    await client.revokeToken('x');
    assert.deepEqual(calls.at(-1).slice(0, 2), ['DELETE', '/api/tokens/x']);
  });
});
