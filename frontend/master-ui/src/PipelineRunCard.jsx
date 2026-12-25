import { useState } from 'react';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Textarea } from '@/components/ui/textarea';
import { useLocale } from './LocaleProvider.jsx';
import { errorMessage, message } from './locale.mjs';
import { buildPipelineRequest } from './jobPolicy.mjs';

const EXAMPLE = JSON.stringify([
  { node_id: 'square', source: 'return get(input, "n") * get(input, "n");', input: { n: 7 }, max_cpt: 1000 },
  { node_id: 'plus-one', source: 'return get(get(input, "deps"), "square") + 1;', depends_on: ['square'], max_cpt: 1000 },
], null, 2);

export function PipelineRunCard({ token, api }) {
  const { t } = useLocale();
  const [name, setName] = useState('');
  const [nodesText, setNodesText] = useState(EXAMPLE);
  const [budget, setBudget] = useState('');
  const [error, setError] = useState(null);
  const [created, setCreated] = useState('');
  const [busy, setBusy] = useState(false);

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
          <CardDescription>{t('Each node is an hcode function that runs after the nodes it depends on.')}</CardDescription>
        </div>
      </CardHeader>
      <CardContent>
        <form className="space-y-3" onSubmit={submit}>
          {error ? <p className="field-error" role="alert">{t(error)}</p> : null}
          {created ? <p className="form-note" role="status">{t(message('Pipeline {id} started. Follow it under Jobs.', { id: { raw: created } }))}</p> : null}
          <div className="space-y-1">
            <Label htmlFor="pipeline-name">{t('Name')}</Label>
            <Input id="pipeline-name" maxLength={128} value={name} onChange={(e) => setName(e.target.value)} />
          </div>
          <div className="space-y-1">
            <Label htmlFor="pipeline-nodes">{t('Nodes (JSON)')}</Label>
            <Textarea id="pipeline-nodes" rows={12} spellCheck={false} value={nodesText} onChange={(e) => setNodesText(e.target.value)} />
          </div>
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
