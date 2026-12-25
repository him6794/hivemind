import { message } from './locale.mjs';

export const MAX_JOB_ITEMS = 1000;

export function parseJobInputs(text) {
  let value;
  try {
    value = JSON.parse(text);
  } catch {
    return { error: message('Inputs must be a JSON array.') };
  }
  if (!Array.isArray(value)) return { error: message('Inputs must be a JSON array.') };
  if (value.length === 0 || value.length > MAX_JOB_ITEMS) {
    return { error: message('A job takes 1 to {max} inputs.', { max: MAX_JOB_ITEMS }) };
  }
  return { inputs: value };
}

function positiveInteger(text) {
  const value = Number(String(text).trim());
  return Number.isSafeInteger(value) && value > 0 ? value : null;
}

export function buildJobRequest({ name, source, inputsText, perItemCap, jobCap, reduceSource }) {
  if (!source.trim()) return { error: message('Enter the function to run.') };
  const parsed = parseJobInputs(inputsText);
  if (parsed.error) return { error: parsed.error };
  const perItem = positiveInteger(perItemCap);
  if (perItem === null) return { error: message('Caps must be whole numbers above zero.') };
  const body = { name: name.trim(), task_source: source, inputs: parsed.inputs, per_item_max_cpt: perItem };
  if (String(jobCap).trim()) {
    const total = positiveInteger(jobCap);
    if (total === null) return { error: message('Caps must be whole numbers above zero.') };
    body.job_max_cpt = total;
  }
  if (reduceSource.trim()) body.reduce_source = reduceSource;
  return { body };
}

export function jobProgress(job) {
  const total = Number(job.item_count) || 0;
  const done = ['completed', 'failed', 'refused', 'cancelled']
    .reduce((sum, key) => sum + (Number(job[key]) || 0), 0);
  return { done, total, percent: total ? Math.min(100, Math.round((done / total) * 100)) : 0 };
}

export function isJobActive(job) {
  return job.state === 'running' || job.state === 'cancelling';
}

export function buildPipelineRequest({ name, nodesText, budget }) {
  let nodes;
  try {
    nodes = JSON.parse(nodesText);
  } catch {
    nodes = null;
  }
  if (!Array.isArray(nodes) || nodes.length === 0) return { error: message('Nodes must be a non-empty JSON array.') };
  const body = { name: name.trim(), nodes };
  if (String(budget).trim()) {
    const value = positiveInteger(budget);
    if (value === null) return { error: message('Caps must be whole numbers above zero.') };
    body.budget_cpt = value;
  }
  return { body };
}
