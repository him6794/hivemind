import test from 'node:test';
import assert from 'node:assert/strict';
import { PIPELINE_TEMPLATES, pipelineStages, withProgramNode } from './pipelineTemplates.mjs';
import { buildPipelineRequest } from './jobPolicy.mjs';

test('every template is a pipeline that can be sent as it is', () => {
  for (const template of PIPELINE_TEMPLATES) {
    const nodesText = JSON.stringify(template.nodes);
    assert.ok(pipelineStages(nodesText).length >= 2, template.id);
    assert.ok(template.nodes.every((node) => node.source && node.max_cpt > 0), template.id);
    assert.deepEqual(buildPipelineRequest({ name: 'n', nodesText, budget: '' }).body.nodes, template.nodes);
  }
});

test('nodes are shown in the stage they can run in', () => {
  const stages = pipelineStages(JSON.stringify([
    { node_id: 'last', depends_on: ['a', 'b'], max_cpt: 3 },
    { node_id: 'a', max_cpt: 1 },
    { node_id: 'b', depends_on: ['a'], runtime: 'wasm-wasi-v1', max_cpt: 2 },
  ]));
  assert.deepEqual(stages.map((stage) => stage.map((node) => node.id)), [['a'], ['b'], ['last']]);
  assert.equal(stages[1][0].runtime, 'wasm-wasi-v1');
});

test('unfinished text, a cycle and a missing node have no stages', () => {
  assert.equal(pipelineStages('[{'), null);
  assert.equal(pipelineStages('[{"node_id":"a","depends_on":["b"]},{"node_id":"b","depends_on":["a"]}]'), null);
  assert.equal(pipelineStages('[{"node_id":"a","depends_on":["gone"]}]'), null);
});

test('a program becomes a node with a name of its own', () => {
  const once = withProgramNode('[]', 'my words.wasm', 'AGFzbQEAAAA=');
  const twice = JSON.parse(withProgramNode(once, 'my words.wasm', 'AGFzbQEAAAA='));
  assert.deepEqual(twice.map((node) => node.node_id), ['my-words', 'my-words-2']);
  assert.equal(twice[0].runtime, 'wasm-wasi-v1');
  assert.equal(withProgramNode('{', 'a.wasm', ''), null);
});
