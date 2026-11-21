import { useMemo, useState } from 'react';
import { Play, Workflow } from 'lucide-react';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { useLocale } from './LocaleProvider.jsx';
import { PIPELINE_TEMPLATES, buildDagPipelineGraph } from './pipelineTemplates.mjs';

const STATE_LABELS = {
  pending: 'Pending',
  ready: 'Ready',
  running: 'Running',
  completed: 'Completed',
};

// A preview of how a DAG template would run. Nothing is submitted from this panel.
export function PipelinesPanel() {
  const { t } = useLocale();
  const [selectedId, setSelectedId] = useState(PIPELINE_TEMPLATES[0].id);
  const [simulatedStep, setSimulatedStep] = useState(0);

  const activeTemplate = useMemo(
    () => PIPELINE_TEMPLATES.find((tpl) => tpl.id === selectedId) ?? PIPELINE_TEMPLATES[0],
    [selectedId],
  );

  const previewNodes = useMemo(() => {
    return activeTemplate.nodes.map((node, index) => {
      let state = 'pending';
      let billed_cpt = 0;
      if (index < simulatedStep) {
        state = 'completed';
        billed_cpt = Math.max(1, Math.round(node.max_cpt * 0.7));
      } else if (index === simulatedStep && simulatedStep > 0) {
        state = 'running';
      } else if (node.depends_on.length === 0) {
        state = 'ready';
      }
      return { ...node, state, billed_cpt };
    });
  }, [activeTemplate, simulatedStep]);

  const graph = useMemo(
    () => buildDagPipelineGraph(previewNodes, activeTemplate.defaultBudgetCpt),
    [previewNodes, activeTemplate],
  );

  return (
    <div className="space-y-4">
      <Card>
        <CardHeader className="section-card-header">
          <div>
            <CardTitle className="section-title flex items-center gap-2">
              <Workflow aria-hidden="true" className="size-4" />
              {t('Standard Compute Templates & DAG Pipelines')}
            </CardTitle>
            <CardDescription>
              {t('Zero-boilerplate templates for ONNX inference, Whisper audio, embeddings, WASM image batches, and Monte Carlo simulations.')}
            </CardDescription>
          </div>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="grid gap-3 md:grid-cols-3">
            {PIPELINE_TEMPLATES.map((tpl) => {
              const selected = tpl.id === activeTemplate.id;
              return (
                <button
                  key={tpl.id}
                  type="button"
                  onClick={() => {
                    setSelectedId(tpl.id);
                    setSimulatedStep(0);
                  }}
                  className={`rounded-lg border p-3 text-left transition ${
                    selected ? 'border-primary bg-primary/5' : 'border-border hover:bg-muted/50'
                  }`}
                >
                  <div className="mb-1 flex items-center justify-between gap-2">
                    <span className="font-medium text-sm">{t(tpl.name)}</span>
                    <Badge variant="outline">{tpl.runtime}</Badge>
                  </div>
                  <p className="text-xs text-muted-foreground">{t(tpl.description)}</p>
                  <div className="mt-2 text-xs text-muted-foreground">
                    {t('{count} nodes · Cap {cap} CPT', { count: tpl.nodes.length, cap: tpl.defaultBudgetCpt })}
                  </div>
                </button>
              );
            })}
          </div>

          <div className="rounded-md border p-3 space-y-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div>
                <h3 className="text-sm font-semibold">{t('{name} — Visual DAG Stages', { name: activeTemplate.name })}</h3>
                <p className="text-xs text-muted-foreground">
                  {t('Progress: {percent}% ({completed}/{total} completed) · Billed {billed} / {cap} CPT', {
                    percent: graph.progressPct,
                    completed: graph.counts.completed,
                    total: graph.counts.total,
                    billed: graph.totalBilledCpt,
                    cap: graph.budgetCapCpt,
                  })}
                </p>
              </div>
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => setSimulatedStep((s) => (s + 1) % (activeTemplate.nodes.length + 1))}
              >
                <Play aria-hidden="true" className="size-3.5" />
                {t('Preview Step')}
              </Button>
            </div>

            <div className="grid gap-3 md:grid-cols-3">
              {graph.stages.map((stage) => (
                <div key={stage.stageIndex} className="rounded-md bg-muted/40 p-2 space-y-2">
                  <div className="text-xs font-semibold uppercase text-muted-foreground">
                    {t('Stage {number}', { number: stage.stageIndex + 1 })}
                  </div>
                  {stage.nodes.map((node) => (
                    <div key={node.id} className="rounded border bg-background p-2 text-xs space-y-1">
                      <div className="flex items-center justify-between">
                        <span className="font-medium">{node.id}</span>
                        <Badge variant={node.state === 'completed' ? 'default' : 'secondary'}>
                          {t(STATE_LABELS[node.state] ?? 'Pending')}
                        </Badge>
                      </div>
                      <div className="text-muted-foreground">
                        {t('Kind: {kind} · max {max} CPT', { kind: node.kind, max: node.maxCpt })}
                      </div>
                    </div>
                  ))}
                </div>
              ))}
            </div>
          </div>
        </CardContent>
      </Card>
    </div>
  );
}
