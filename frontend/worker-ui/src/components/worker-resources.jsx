import { useEffect, useRef, useState } from 'react';
import { useLocale } from '../LocaleProvider.jsx';
import {
  LIMIT_RANGES,
  backendLabel,
  buildResourceSettingsRequest,
  chooseModel,
  draftFromView,
  limitNotice,
  modelRows,
  modelStateKey,
  temperatureNotice,
  resourceStatusView,
  threadsForCpuLimit,
  validateResourceDraft,
} from '../workerResources.mjs';
import { fetchWithDeadline } from '../workerStartup.mjs';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Button } from '@/components/ui/button';
import { Label } from '@/components/ui/label';

const PROBLEM_TEXT = {
  limits: 'Check the limits: each value must be a whole number inside its range.',
  schedule: 'Choose a schedule.',
  schedule_hours: 'A time window needs two different hours.',
  models: 'Pick models from the signed catalog, or choose automatic.',
};

// Saving can wait for the hosted models to stop and start, which takes a while for a large model.
const READ_TIMEOUT_MS = 15000;
const SAVE_TIMEOUT_MS = 90000;

function fetchJsonWithDeadline(url, options, timeoutMs = READ_TIMEOUT_MS) {
  return fetchWithDeadline(fetch, url, options, {
    timeoutMs,
    consumeResponse: async (response) => ({ ok: response.ok, status: response.status, data: await response.json() }),
  });
}

export function WorkerResources({ workerControlBase, token, backendReady, onUnauthorized }) {
  const [view, setView] = useState(null);
  const [draft, setDraft] = useState(null);
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);
  const generation = useRef(0);
  const unsaved = useRef(false);
  const unauthorized = useRef(onUnauthorized);
  unauthorized.current = onUnauthorized;

  useEffect(() => {
    const current = ++generation.current;
    setView(null);
    setDraft(null);
    setError('');
    setSaving(false);
    unsaved.current = false;
    if (!token || !backendReady) return undefined;
    const controller = new AbortController();
    let pending = false;
    const refresh = async () => {
      if (pending) return;
      pending = true;
      try {
        const request = buildResourceSettingsRequest(workerControlBase, token);
        const response = await fetchJsonWithDeadline(request.url, { ...request.options, signal: controller.signal });
        if (generation.current !== current) return;
        if (response.status === 401) { unauthorized.current?.(); return; }
        if (!response.ok || !response.data.success) throw new Error('Limits are unavailable.');
        setView(response.data);
        // A refresh updates the status but keeps the edits the user has not saved yet.
        setDraft((existing) => (unsaved.current && existing ? existing : draftFromView(response.data)));
        setError('');
      } catch {
        if (generation.current === current) {
          setView(null);
          setError('Limits are unavailable.');
        }
      } finally {
        pending = false;
      }
    };
    void refresh();
    const timer = setInterval(refresh, 10000);
    return () => {
      ++generation.current;
      controller.abort();
      clearInterval(timer);
    };
  }, [token, workerControlBase, backendReady]);

  function edit(next) {
    unsaved.current = true;
    setDraft(next);
  }

  async function save(event) {
    event.preventDefault();
    if (!draft) return;
    const current = generation.current;
    setSaving(true);
    setError('');
    try {
      const request = buildResourceSettingsRequest(workerControlBase, token, draft);
      const response = await fetchJsonWithDeadline(request.url, request.options, SAVE_TIMEOUT_MS);
      if (generation.current !== current) return;
      if (response.status === 401) { unauthorized.current?.(); return; }
      if (!response.ok || !response.data.success) {
        throw new Error(response.data?.status_message || 'Resource settings could not be saved.');
      }
      unsaved.current = false;
      setView(response.data);
      setDraft(draftFromView(response.data));
    } catch (saveError) {
      if (generation.current === current) {
        setError(saveError?.message && !saveError.message.startsWith('Invalid resource settings')
          ? saveError.message
          : 'Resource settings could not be saved.');
      }
    } finally {
      if (generation.current === current) setSaving(false);
    }
  }

  return <ResourcePanel view={view} draft={draft} error={error} saving={saving} onChange={edit} onSave={save} />;
}

function LimitSlider({ id, label, value, range, unit, hint, notice, disabled, onChange }) {
  const { t } = useLocale();
  return <div className="grid gap-2">
    <div className="flex items-center justify-between gap-2">
      <Label htmlFor={id}>{label}</Label>
      <span className="text-sm tabular-nums">{value}{unit}</span>
    </div>
    <input
      id={id}
      type="range"
      min={range.min}
      max={range.max}
      step={range.step}
      value={value}
      disabled={disabled}
      onChange={(event) => onChange(event.target.value)}
      className="w-full"
    />
    {hint ? <p className="text-xs text-muted-foreground">{hint}</p> : null}
    {notice ? <p className="text-xs text-amber-700 dark:text-amber-400">{t(notice)}</p> : null}
  </div>;
}

function HourSelect({ id, label, value, disabled, onChange }) {
  return <div className="grid gap-2">
    <Label htmlFor={id}>{label}</Label>
    <select
      id={id}
      className="h-9 rounded-md border bg-background px-3 text-sm"
      value={value}
      disabled={disabled}
      onChange={(event) => onChange(Number(event.target.value))}
    >
      {Array.from({ length: 24 }, (_, hour) => (
        <option key={hour} value={hour}>{`${String(hour).padStart(2, '0')}:00`}</option>
      ))}
    </select>
  </div>;
}

export function ResourcePanel({ view, draft, error, saving, onChange, onSave }) {
  const { t } = useLocale();
  const status = resourceStatusView(view);
  const problems = draft ? validateResourceDraft(draft) : [];
  const rows = modelRows(view);
  const cores = Number(view?.cpu_cores) || 0;
  const protection = draft?.protection;
  const models = draft?.models;
  const schedule = protection?.schedule;
  const disabled = saving || !draft;

  const setProtection = (field, value) => onChange({ ...draft, protection: { ...protection, [field]: value } });
  const setSchedule = (mode) => {
    const window = mode === 'time_window'
      ? { mode, start_hour: schedule?.start_hour ?? 22, end_hour: schedule?.end_hour ?? 7 }
      : { mode };
    onChange({ ...draft, protection: { ...protection, schedule: window } });
  };
  const setWindowHour = (field, value) => onChange({ ...draft, protection: { ...protection, schedule: { ...schedule, [field]: value } } });
  const setModels = (next) => onChange({ ...draft, models: next });

  return <Card>
    <CardHeader>
      <CardTitle className="text-base">{t('Resources and models')}</CardTitle>
      <CardDescription>{t('Choose how much of this computer the Worker may use, and which models it hosts.')}</CardDescription>
    </CardHeader>
    <CardContent>
      {error ? <p role="alert">{t(error)}</p> : null}
      {view ? <p role="status">{t(status.statusKey)}</p> : null}
      {view && !view.model_host_running ? <p className="text-sm text-muted-foreground">{t('The LLM host is not running on this Worker, so model choices take effect when it starts.')}</p> : null}
      {draft ? <form className="grid gap-5 mt-4" onSubmit={onSave}>
        <fieldset className="grid gap-3">
          <legend className="text-sm font-medium">{t('Schedule')}</legend>
          <div className="grid gap-2">
            <Label htmlFor="resource-schedule">{t('When this computer accepts work')}</Label>
            <select
              id="resource-schedule"
              className="h-9 rounded-md border bg-background px-3 text-sm"
              value={schedule?.mode ?? 'always'}
              disabled={disabled}
              onChange={(event) => setSchedule(event.target.value)}
            >
              <option value="always">{t('Always available')}</option>
              <option value="time_window">{t('Only in a time window')}</option>
              <option value="ac_power_only">{t('Only when plugged in')}</option>
            </select>
          </div>
          {schedule?.mode === 'time_window' ? <div className="grid grid-cols-2 gap-3">
            <HourSelect id="resource-start-hour" label={t('Start hour')} value={schedule.start_hour} disabled={disabled} onChange={(value) => setWindowHour('start_hour', value)} />
            <HourSelect id="resource-end-hour" label={t('End hour')} value={schedule.end_hour} disabled={disabled} onChange={(value) => setWindowHour('end_hour', value)} />
          </div> : null}
        </fieldset>

        <fieldset className="grid gap-4">
          <legend className="text-sm font-medium">{t('Resource limits')}</legend>
          {temperatureNotice(view) ? (
            <p className="text-xs text-amber-700 dark:text-amber-400">{t(temperatureNotice(view))}</p>
          ) : null}
          <LimitSlider
            id="resource-cpu"
            label={t('CPU limit')}
            value={protection?.max_cpu_percent ?? LIMIT_RANGES.max_cpu_percent.min}
            range={LIMIT_RANGES.max_cpu_percent}
            unit="%"
            hint={cores > 0 ? `${t('CPU threads for the hosted models')}: ${threadsForCpuLimit(protection?.max_cpu_percent, cores)} / ${cores}` : undefined}
            disabled={disabled}
            onChange={(value) => setProtection('max_cpu_percent', value)}
          />
          <p className="text-xs text-muted-foreground">{t('Changing the CPU limit restarts the hosted models.')}</p>
          <LimitSlider
            id="resource-vram"
            label={t('Memory limit (VRAM)')}
            value={protection?.max_vram_percent ?? 1}
            range={LIMIT_RANGES.max_vram_percent}
            unit="%"
            notice={limitNotice(view, 'max_vram_percent')}
            disabled={disabled}
            onChange={(value) => setProtection('max_vram_percent', value)}
          />
          <LimitSlider
            id="resource-disk"
            label={t('Model cache limit (GB)')}
            value={protection?.max_disk_gb ?? 1}
            range={LIMIT_RANGES.max_disk_gb}
            unit=" GB"
            notice={limitNotice(view, 'max_disk_gb')}
            disabled={disabled}
            onChange={(value) => setProtection('max_disk_gb', value)}
          />
          <LimitSlider
            id="resource-upload"
            label={t('Upload limit (Mbps)')}
            value={protection?.max_upload_mbps ?? 1}
            range={LIMIT_RANGES.max_upload_mbps}
            unit=" Mbps"
            notice={limitNotice(view, 'max_upload_mbps')}
            disabled={disabled}
            onChange={(value) => setProtection('max_upload_mbps', value)}
          />
          <LimitSlider
            id="resource-download"
            label={t('Download limit (Mbps)')}
            value={protection?.max_download_mbps ?? 1}
            range={LIMIT_RANGES.max_download_mbps}
            unit=" Mbps"
            notice={limitNotice(view, 'max_download_mbps')}
            disabled={disabled}
            onChange={(value) => setProtection('max_download_mbps', value)}
          />
        </fieldset>

        <fieldset className="grid gap-3">
          <legend className="text-sm font-medium">{t('Models this Worker hosts')}</legend>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="radio"
              name="resource-model-mode"
              value="auto_recommended"
              checked={models?.mode === 'auto_recommended'}
              disabled={disabled}
              onChange={() => setModels({ mode: 'auto_recommended' })}
            />
            {t('Automatic (recommended)')}
          </label>
          <label className="flex items-center gap-2 text-sm">
            <input
              type="radio"
              name="resource-model-mode"
              value="manual_pinned"
              checked={models?.mode === 'manual_pinned'}
              disabled={disabled}
              onChange={() => setModels({ mode: 'manual_pinned', pinned_model_ids: models?.pinned_model_ids ?? [] })}
            />
            {t('Choose models')}
          </label>
          {models?.mode === 'auto_recommended' ? <p className="text-xs text-muted-foreground">{t('Automatic hosts one size of each model: the larger one when this computer has room for a useful context, otherwise the smaller one.')}</p> : null}
          {models?.mode === 'manual_pinned' && backendLabel(view?.backend) ? <p className="text-xs text-muted-foreground">{t('Backend')}: {backendLabel(view.backend)}</p> : null}
          {models?.mode === 'manual_pinned' ? <p className="text-xs text-muted-foreground">{t('Pick one quantization of each model.')}</p> : null}
          {models?.mode === 'manual_pinned' ? <ul className="grid gap-2">
            {rows.map((row) => {
              const stateKey = modelStateKey(row.state);
              const failed = row.state === 'failed';
              return (
                <li key={row.id} className="flex flex-wrap items-center gap-2 text-sm">
                  <label className="flex items-center gap-2">
                    <input
                      type="checkbox"
                      checked={models.pinned_model_ids.includes(row.id)}
                      disabled={disabled}
                      onChange={(event) => setModels({ mode: 'manual_pinned', pinned_model_ids: chooseModel(models.pinned_model_ids, row.id, event.target.checked, rows) })}
                    />
                    {row.name}
                  </label>
                  {row.quantization ? <span className="rounded border px-1 text-xs">{row.quantization}</span> : null}
                  <span className="text-muted-foreground">{`${row.sizeMb} MB`}</span>
                  {row.maxOutputTokens !== null ? <span className="text-muted-foreground">{t('Up to {count} output tokens', { count: row.maxOutputTokens })}</span> : null}
                  {row.contextSize !== null ? <span className="text-muted-foreground">{t('Context: {count} tokens', { count: row.contextSize })}</span> : null}
                  {stateKey ? <span className={failed ? 'text-amber-700 dark:text-amber-400' : 'text-muted-foreground'}>{t(stateKey)}</span> : null}
                  {row.state === 'shared' && row.stateDetail ? <span className="text-xs text-muted-foreground">{t('Layers {range} here', { range: row.stateDetail })}</span> : null}
                  {failed && row.stateDetail ? <span className="text-xs text-amber-700 dark:text-amber-400">{row.stateDetail}</span> : null}
                </li>
              );
            })}
          </ul> : null}
        </fieldset>

        {problems.length > 0 ? <p role="alert">{problems.map((problem) => t(PROBLEM_TEXT[problem])).join(' ')}</p> : null}
        <Button type="submit" disabled={disabled || problems.length > 0}>
          {t(saving ? 'Saving resource settings…' : 'Save resource settings')}
        </Button>
      </form> : null}
    </CardContent>
  </Card>;
}
