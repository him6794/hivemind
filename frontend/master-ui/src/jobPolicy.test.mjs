import test from 'node:test';
import assert from 'node:assert/strict';
import { jobProgress, parseJobInputs, buildJobRequest, buildPipelineRequest, isJobActive } from './jobPolicy.mjs';

test('inputs are a non-empty JSON array of at most 1000 values', () => {
  assert.deepEqual(parseJobInputs('[1,{"a":2}]').inputs, [1, { a: 2 }]);
  for (const bad of ['', '{', '{"a":1}', '[]', JSON.stringify(Array(1001).fill(1))]) {
    assert.ok(parseJobInputs(bad).error, bad.slice(0, 20));
  }
});

test('a job request needs a function and positive whole caps', () => {
  const form = { name: ' n ', source: 'fn main() {}', inputsText: '[1]', perItemCap: '5', jobCap: '', reduceSource: '  ' };
  assert.deepEqual(buildJobRequest(form).body, { name: 'n', task_source: 'fn main() {}', inputs: [1], per_item_max_cpt: 5 });
  assert.equal(buildJobRequest({ ...form, jobCap: '9', reduceSource: 'fn main() {}' }).body.job_max_cpt, 9);
  for (const patch of [{ source: ' ' }, { perItemCap: '0' }, { perItemCap: '1.5' }, { jobCap: '-1' }]) {
    assert.ok(buildJobRequest({ ...form, ...patch }).error, JSON.stringify(patch));
  }
});

test('progress counts every finished item and never exceeds 100', () => {
  const job = { item_count: 4, completed: 1, failed: 1, refused: 0, cancelled: 0 };
  assert.deepEqual(jobProgress(job), { done: 2, total: 4, percent: 50 });
  assert.deepEqual(jobProgress({}), { done: 0, total: 0, percent: 0 });
});

test('only running and cancelling jobs are still changing', () => {
  assert.equal(isJobActive({ state: 'running' }), true);
  assert.equal(isJobActive({ state: 'cancelling' }), true);
  assert.equal(isJobActive({ state: 'completed' }), false);
});

test('a pipeline request takes a JSON node list and an optional budget', () => {
  const nodes = [{ node_id: 'a', source: 'return 1;', max_cpt: 5 }];
  const request = buildPipelineRequest({ name: ' p ', nodesText: JSON.stringify(nodes), budget: '' });
  assert.deepEqual(request.body, { name: 'p', nodes });
  assert.equal(buildPipelineRequest({ name: '', nodesText: JSON.stringify(nodes), budget: '9' }).body.budget_cpt, 9);
  for (const [nodesText, budget] of [['', ''], ['{}', ''], ['[]', ''], [JSON.stringify(nodes), '0']]) {
    assert.ok(buildPipelineRequest({ name: '', nodesText, budget }).error, nodesText);
  }
});
