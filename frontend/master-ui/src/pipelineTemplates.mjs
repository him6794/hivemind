// Pipelines that run as they are, to start from. Every source is hcode.

const lines = (...text) => text.join('\n');

const SIMULATE = lines(
  '// Throws points at a square and counts those inside the circle. The same seed gives the same answer.',
  'let state = get(input, "seed");',
  'let hits = 0;',
  'let i = 0;',
  'while i < get(input, "points") {',
  '  let state = (state * 48271) % 2147483647;',
  '  let x = state / 2147483647.0;',
  '  let state = (state * 48271) % 2147483647;',
  '  let y = state / 2147483647.0;',
  '  if x * x + y * y < 1.0 { let hits = hits + 1; }',
  '  let i = i + 1;',
  '}',
  'return {"hits": hits, "points": i};',
);

const SUMMARISE = lines(
  'let values = get(input, "values");',
  'let total = 0;',
  'for value in values { let total = total + value; }',
  'let ordered = sort(values);',
  'return {"count": len(values), "total": total, "smallest": ordered[0], "largest": ordered[-1]};',
);

export const PIPELINE_TEMPLATES = [
  {
    id: 'monte-carlo',
    name: 'Monte Carlo simulation',
    description: 'Three nodes estimate π with different random points; the last one combines them.',
    nodes: [
      ...[101, 202, 303].map((seed, index) => ({
        node_id: `simulate-${index + 1}`,
        source: SIMULATE,
        input: { seed, points: 500 },
        max_cpt: 100_000,
      })),
      {
        node_id: 'combine',
        source: lines(
          'let deps = get(input, "deps");',
          'let hits = 0;',
          'let points = 0;',
          'for name in keys(deps) {',
          '  let hits = hits + get(get(deps, name), "hits");',
          '  let points = points + get(get(deps, name), "points");',
          '}',
          'return {"pi": 4.0 * hits / points, "points": points};',
        ),
        depends_on: ['simulate-1', 'simulate-2', 'simulate-3'],
        max_cpt: 10_000,
      },
    ],
  },
  {
    id: 'summary',
    name: 'Summarize data in parts',
    description: 'Each node summarizes its part of the numbers; the last one merges the summaries.',
    nodes: [
      { node_id: 'part-1', source: SUMMARISE, input: { values: [12, 7, 31, 4] }, max_cpt: 10_000 },
      { node_id: 'part-2', source: SUMMARISE, input: { values: [9, 28, 3, 16] }, max_cpt: 10_000 },
      {
        node_id: 'merge',
        source: lines(
          'let deps = get(input, "deps");',
          'let count = 0;',
          'let total = 0;',
          'let edges = [];',
          'for name in keys(deps) {',
          '  let part = get(deps, name);',
          '  let count = count + get(part, "count");',
          '  let total = total + get(part, "total");',
          '  let edges = append(append(edges, get(part, "smallest")), get(part, "largest"));',
          '}',
          'let ordered = sort(edges);',
          'return {"count": count, "average": float(total) / count, "smallest": ordered[0], "largest": ordered[-1]};',
        ),
        depends_on: ['part-1', 'part-2'],
        max_cpt: 10_000,
      },
    ],
  },
  {
    id: 'tensor-file',
    name: 'Pass a tensor file on',
    description: 'The first node saves a tensor; the second loads it as a file instead of as text.',
    nodes: [
      { node_id: 'make', source: 'save_tensor("weights", tensor([1.5, 2.5, 4.0]));\nreturn "saved";', max_cpt: 10_000 },
      {
        node_id: 'use',
        source: 'return tolist(load_tensor("make.weights", "weights") * 2.0);',
        depends_on: ['make'],
        max_cpt: 10_000,
      },
    ],
  },
];

/** The nodes of a pipeline by the stage they can run in, or null when the text is not a runnable pipeline. */
export function pipelineStages(nodesText) {
  let nodes;
  try {
    nodes = JSON.parse(nodesText);
  } catch {
    return null;
  }
  if (!Array.isArray(nodes) || nodes.some((node) => !node?.node_id)) return null;
  const stages = [];
  const done = new Set();
  let rest = nodes;
  while (rest.length > 0) {
    const ready = rest.filter((node) => [node.depends_on ?? []].flat().every((id) => done.has(id)));
    if (ready.length === 0) return null; // a cycle, or a node that is not there
    ready.forEach((node) => done.add(node.node_id));
    stages.push(ready.map((node) => ({ id: node.node_id, runtime: node.runtime ?? 'hcode', maxCpt: node.max_cpt ?? 0 })));
    rest = rest.filter((node) => !ready.includes(node));
  }
  return stages;
}

/** The pipeline with one more node, which runs a compiled program, or null when the text is not a list. */
export function withProgramNode(nodesText, fileName, source) {
  let nodes;
  try {
    nodes = nodesText.trim() ? JSON.parse(nodesText) : [];
  } catch {
    return null;
  }
  if (!Array.isArray(nodes)) return null;
  const base = fileName.replace(/\.wasm$/i, '').replace(/[^A-Za-z0-9_-]+/g, '-').slice(0, 40) || 'program';
  let id = base;
  for (let n = 2; nodes.some((node) => node?.node_id === id); n += 1) id = `${base}-${n}`;
  return JSON.stringify([...nodes, { node_id: id, runtime: 'wasm-wasi-v1', source, input: {}, depends_on: [], max_cpt: 100_000 }], null, 2);
}
