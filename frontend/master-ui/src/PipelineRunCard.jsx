import { useMemo, useState } from 'react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Textarea } from '@/components/ui/textarea';
import { useLocale } from './LocaleProvider.jsx';
import { errorMessage, message } from './locale.mjs';
import { buildPipelineRequest } from './jobPolicy.mjs';
import { PIPELINE_TEMPLATES, pipelineStages, withProgramNode } from './pipelineTemplates.mjs';
import { encodeWasm, WASM_MAX_BYTES } from './taskRequest.mjs';

const templateText = (template) => JSON.stringify(template.nodes, null, 2);

export function PipelineRunCard({ token, api }) {
  const { t } = useLocale();
  const [name, setName] = useState('');
  const [nodesText, setNodesText] = useState(() => templateText(PIPELINE_TEMPLATES[0]));
  const stages = useMemo(() => pipelineStages(nodesText), [nodesText]);
  const [budget, setBudget] = useState('');
  const [error, setError] = useState(null);
  const [created, setCreated] = useState('');
  const [busy, setBusy] = useState(false);

  function applyTemplate(template) {
    setNodesText(templateText(template));
    setError(null);
    setCreated('');
  }

  async function addProgram(file) {
    if (!file) return;
    const source = file.size > WASM_MAX_BYTES ? null : encodeWasm(new Uint8Array(await file.arrayBuffer()));
    if (!source) return setError('Choose a WebAssembly program (.wasm) of at most 1 MiB.');
    const next = withProgramNode(nodesText, file.name, source);
    if (next === null) return setError(message('Nodes must be a non-empty JSON array.'));
    setNodesText(next);
    setError(null);
  }

  async function submit(event) {
    event.preventDefault();
    setCreated('');
    const request = buildPipelineRequest({ name, nodesText, budget });
    if (request.error) return setError(request.error);
    setError(null);
    setBusy(true);
    try {
      const { ok, data } = await api('POST', '/api/pipelines', request.body, token);
      if (!ok || data.success === false) throw new Error(data.message);
      setCreated(data.pipeline_id);
    } catch (failure) {
      setError(errorMessage(failure, 'The pipeline was not created.'));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card>
      <CardHeader className="section-card-header">
        <div>
          <CardTitle className="section-title" role="heading" aria-level="2">{t('Run a pipeline')}</CardTitle>
          <CardDescription>{t('Each node runs after the nodes it depends on and receives their results.')}</CardDescription>
        </div>
      </CardHeader>
      <CardContent>
        <form className="space-y-3" onSubmit={submit}>
          {error ? <p className="field-error" role="alert">{t(error)}</p> : null}
          {created ? <p className="form-note" role="status">{t(message('Pipeline {id} started. Follow it under Jobs.', { id: { raw: created } }))}</p> : null}
          <div className="grid gap-3 md:grid-cols-3" role="group" aria-label={t('Start from a template')}>
            {PIPELINE_TEMPLATES.map((template) => (
              <button
                key={template.id}
                type="button"
                aria-pressed={nodesText === templateText(template)}
                onClick={() => applyTemplate(template)}
                className={`rounded-lg border p-3 text-left transition ${
                  nodesText === templateText(template) ? 'border-primary bg-primary/5' : 'border-border hover:bg-muted/50'
                }`}
              >
                <span className="text-sm font-medium">{t(template.name)}</span>
                <p className="text-xs text-muted-foreground">{t(template.description)}</p>
              </button>
            ))}
          </div>
          <div className="space-y-1">
            <Label htmlFor="pipeline-name">{t('Name')}</Label>
            <Input id="pipeline-name" maxLength={128} value={name} onChange={(e) => setName(e.target.value)} />
          </div>
          <div className="space-y-1">
            <Label htmlFor="pipeline-nodes">{t('Nodes (JSON)')}</Label>
            <Textarea id="pipeline-nodes" rows={12} spellCheck={false} value={nodesText} onChange={(e) => setNodesText(e.target.value)} />
          </div>
          <div className="program-file">
            <Label htmlFor="pipeline-program">{t('Add a compiled program (.wasm) as a node')}</Label>
            <input
              id="pipeline-program"
              type="file"
              accept=".wasm,application/wasm"
              onChange={(e) => { void addProgram(e.target.files?.[0]); e.target.value = ''; }}
            />
          </div>
          {stages ? (
            <ol className="grid gap-3 md:grid-cols-3" aria-label={t('Order of the nodes')}>
              {stages.map((stage, index) => (
                <li key={index} className="space-y-2 rounded-md bg-muted/40 p-2">
                  <div className="text-xs font-semibold text-muted-foreground">{t('Stage {number}', { number: index + 1 })}</div>
                  {stage.map((node) => (
                    <div key={node.id} className="flex flex-wrap items-center justify-between gap-2 rounded border bg-background p-2 text-xs">
                      <span className="font-medium">{node.id}</span>
                      <Badge variant="outline">{node.runtime}</Badge>
                      <span className="text-muted-foreground">{t('up to {max} CPT', { max: node.maxCpt })}</span>
                    </div>
                  ))}
                </li>
              ))}
            </ol>
          ) : <p className="form-note">{t('The nodes are not a complete pipeline yet. Check the JSON, and that every node in depends_on exists.')}</p>}
          <div className="space-y-1">
            <Label htmlFor="pipeline-budget">{t('Cap for the job (optional)')}</Label>
            <Input id="pipeline-budget" inputMode="numeric" value={budget} onChange={(e) => setBudget(e.target.value)} />
          </div>
          <Button type="submit" disabled={busy}>{busy ? t('Sending…') : t('Run pipeline')}</Button>
        </form>
      </CardContent>
    </Card>
  );
}
