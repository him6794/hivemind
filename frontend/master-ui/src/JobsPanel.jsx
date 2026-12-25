import { useCallback, useEffect, useState } from 'react';
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from '@/components/ui/alert-dialog';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Textarea } from '@/components/ui/textarea';
import { useLocale } from './LocaleProvider.jsx';
import { errorMessage } from './locale.mjs';
import { buildJobRequest, isJobActive, jobProgress } from './jobPolicy.mjs';

const PAGE = 50;
const EMPTY_FORM = { name: '', source: '', inputsText: '', perItemCap: '', jobCap: '', reduceSource: '' };

export function JobsPanel({ token, api, active }) {
  const { t } = useLocale();
  const [jobs, setJobs] = useState([]);
  const [form, setForm] = useState(EMPTY_FORM);
  const [error, setError] = useState(null);
  // Kept apart from the list's error, which every refresh replaces.
  const [formError, setFormError] = useState(null);
  const [actionError, setActionError] = useState(null);
  const [busy, setBusy] = useState(false);
  const [openJob, setOpenJob] = useState('');
  const [items, setItems] = useState({ total: 0, offset: 0, rows: [] });
  const [pendingCancel, setPendingCancel] = useState(null);

  const refresh = useCallback(async () => {
    try {
      const { ok, data } = await api('GET', '/api/jobs', undefined, token);
      if (!ok || data.success === false) throw new Error(data.message);
      setJobs(data.jobs ?? []);
      setError(null);
    } catch (failure) {
      setError(errorMessage(failure, 'Jobs could not be loaded.'));
    }
  }, [api, token]);

  const loadItems = useCallback(async (jobId, offset) => {
    try {
      const path = `/api/jobs/${encodeURIComponent(jobId)}/items?offset=${offset}&limit=${PAGE}`;
      const { ok, data } = await api('GET', path, undefined, token);
      if (!ok || data.success === false) throw new Error(data.message);
      setItems({ total: data.total, offset, rows: data.items ?? [] });
    } catch (failure) {
      setActionError(errorMessage(failure, 'Job items could not be loaded.'));
    }
  }, [api, token]);

  useEffect(() => {
    if (!active) return undefined;
    void refresh();
    const timer = setInterval(() => void refresh(), 5000);
    return () => clearInterval(timer);
  }, [active, refresh]);

  const field = (key) => ({ value: form[key], onChange: (e) => setForm((current) => ({ ...current, [key]: e.target.value })) });

  async function create(event) {
    event.preventDefault();
    const request = buildJobRequest(form);
    setFormError(request.error ?? null);
    if (request.error) return;
    setBusy(true);
    try {
      const { ok, data } = await api('POST', '/api/jobs', request.body, token);
      if (!ok || data.success === false) throw new Error(data.message);
      setForm(EMPTY_FORM);
      await refresh();
    } catch (failure) {
      setFormError(errorMessage(failure, 'The job was not created.'));
    } finally {
      setBusy(false);
    }
  }

  async function cancel(jobId) {
    setPendingCancel(null);
    setActionError(null);
    try {
      const { ok, data } = await api('POST', `/api/jobs/${encodeURIComponent(jobId)}/cancel`, undefined, token);
      if (!ok || data.success === false) throw new Error(data.message);
      await refresh();
    } catch (failure) {
      setActionError(errorMessage(failure, 'The job was not cancelled.'));
    }
  }

  function toggle(jobId) {
    if (openJob === jobId) return setOpenJob('');
    setOpenJob(jobId);
    setActionError(null);
    setItems({ total: 0, offset: 0, rows: [] });
    void loadItems(jobId, 0);
  }

  return (
    <div className="space-y-4">
      <Card>
        <CardHeader className="section-card-header">
          <div>
            <CardTitle className="section-title" role="heading" aria-level="2">{t('Jobs')}</CardTitle>
            <CardDescription>{t('One function run over many inputs, with a shared budget.')}</CardDescription>
          </div>
        </CardHeader>
        <CardContent className="space-y-3">
          {error ? <p className="field-error" role="alert">{t(error)}</p> : null}
          {actionError ? <p className="field-error" role="alert">{t(actionError)}</p> : null}
          {jobs.length === 0 ? <p className="form-note">{t('No jobs yet.')}</p> : null}
          {jobs.map((job) => {
            const progress = jobProgress(job);
            return (
              <div key={job.job_id} className="rounded-md border p-2 text-sm space-y-1">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <strong>{job.name || job.job_id}</strong>
                  <span className="flex items-center gap-2">
                    <Badge variant="outline">{job.state}</Badge>
                    <Button type="button" variant="outline" size="sm" aria-expanded={openJob === job.job_id} onClick={() => toggle(job.job_id)}>{t('Items')}</Button>
                    {isJobActive(job) && job.state !== 'cancelling' ? (
                      <Button type="button" variant="outline" size="sm" onClick={() => setPendingCancel(job)}>{t('Cancel job')}</Button>
                    ) : null}
                  </span>
                </div>
                <progress className="w-full" max="100" value={progress.percent} aria-label={t('Job progress')} />
                <p className="form-note">
                  {t('{done} of {total} finished · {failed} failed · spent {spent} of {cap} CPT', {
                    done: progress.done, total: progress.total, failed: job.failed, spent: job.spent_cpt, cap: job.job_max_cpt,
                  })}
                </p>
                {job.note ? <p className="form-note">{job.note}</p> : null}
                {openJob === job.job_id ? (
                  <div className="space-y-1">
                    {items.rows.map((item) => (
                      <div key={item.index} className="rounded bg-muted/40 p-2 text-xs">
                        <span className="font-medium">#{item.index} · {item.state} · {item.billed_cpt}/{item.max_cpt} CPT</span>
                        {item.output_preview ? <pre className="overflow-x-auto whitespace-pre-wrap">{item.output_preview}{item.output_truncated ? '…' : ''}</pre> : null}
                        {item.status_message ? <p>{item.status_message}</p> : null}
                      </div>
                    ))}
                    <div className="flex gap-2">
                      <Button type="button" variant="outline" size="sm" disabled={items.offset === 0} onClick={() => void loadItems(job.job_id, Math.max(0, items.offset - PAGE))}>{t('Previous')}</Button>
                      <Button type="button" variant="outline" size="sm" disabled={items.offset + PAGE >= items.total} onClick={() => void loadItems(job.job_id, items.offset + PAGE)}>{t('Next')}</Button>
                    </div>
                  </div>
                ) : null}
              </div>
            );
          })}
        </CardContent>
      </Card>

      <Card>
        <CardHeader className="section-card-header">
          <div>
            <CardTitle className="section-title" role="heading" aria-level="2">{t('New job')}</CardTitle>
          </div>
        </CardHeader>
        <CardContent>
          <form className="space-y-3" onSubmit={create}>
            <div className="space-y-1">
              <Label htmlFor="job-name">{t('Name')}</Label>
              <Input id="job-name" maxLength={128} {...field('name')} />
            </div>
            <div className="space-y-1">
              <Label htmlFor="job-source">{t('Function (hcode)')}</Label>
              <Textarea id="job-source" rows={8} spellCheck={false} {...field('source')} />
            </div>
            <div className="space-y-1">
              <Label htmlFor="job-inputs">{t('Inputs (JSON array, one task each)')}</Label>
              <Textarea id="job-inputs" rows={4} spellCheck={false} {...field('inputsText')} />
            </div>
            <div className="space-y-1">
              <Label htmlFor="job-reduce">{t('Reduce function (optional)')}</Label>
              <Textarea id="job-reduce" rows={4} spellCheck={false} {...field('reduceSource')} />
            </div>
            <div className="flex flex-wrap gap-2">
              <div className="space-y-1">
                <Label htmlFor="job-item-cap">{t('Cap per item (CPT)')}</Label>
                <Input id="job-item-cap" inputMode="numeric" {...field('perItemCap')} />
              </div>
              <div className="space-y-1">
                <Label htmlFor="job-cap">{t('Cap for the job (optional)')}</Label>
                <Input id="job-cap" inputMode="numeric" {...field('jobCap')} />
              </div>
            </div>
            {formError ? <p className="field-error" role="alert">{t(formError)}</p> : null}
            <Button type="submit" disabled={busy}>{busy ? t('Sending…') : t('Create job')}</Button>
          </form>
        </CardContent>
      </Card>

      <AlertDialog open={!!pendingCancel} onOpenChange={(open) => { if (!open) setPendingCancel(null); }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t('Cancel this job?')}</AlertDialogTitle>
            <AlertDialogDescription>{t('Unfinished items will be stopped. This cannot be undone.')}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t('Keep job')}</AlertDialogCancel>
            <AlertDialogAction onClick={() => void cancel(pendingCancel.job_id)}>{t('Cancel job')}</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}
