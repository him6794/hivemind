// Request, validation and display helpers for the Worker's resource limits and hosted-model choice.
// The ranges mirror the Worker's own checks in worker-executor/src/resource_settings.rs.

export const SCHEDULE_MODES = ['always', 'time_window', 'ac_power_only'];
export const MODEL_MODES = ['auto_recommended', 'manual_pinned'];
export const MAX_PINNED_MODELS = 8;

// The sliders stay inside these ranges. The Worker accepts a little more for the disk cache.
// Every step is 1, so the stored value is always the value the slider shows.
export const LIMIT_RANGES = {
  max_cpu_percent: { min: 5, max: 100, step: 1 },
  max_vram_percent: { min: 1, max: 100, step: 1 },
  max_disk_gb: { min: 1, max: 1000, step: 1 },
  max_upload_mbps: { min: 1, max: 10000, step: 1 },
  max_download_mbps: { min: 1, max: 10000, step: 1 },
};

const MODEL_ID = /^[A-Za-z0-9._-]{1,64}$/;

function isWholeNumberInRange(value, { min, max }) {
  const number = typeof value === 'string' && value.trim() !== '' ? Number(value) : value;
  return Number.isInteger(number) && number >= min && number <= max;
}

function isHour(value) {
  return isWholeNumberInRange(value, { min: 0, max: 23 });
}

// Returns the list of problems with a draft. An empty list means the draft can be saved.
export function validateResourceDraft(draft) {
  const problems = [];
  const protection = draft?.protection;
  if (!protection) return ['limits'];

  for (const [field, range] of Object.entries(LIMIT_RANGES)) {
    if (!isWholeNumberInRange(protection[field], range)) problems.push('limits');
  }

  const schedule = protection.schedule;
  if (!schedule || !SCHEDULE_MODES.includes(schedule.mode)) {
    problems.push('schedule');
  } else if (schedule.mode === 'time_window') {
    const start = Number(schedule.start_hour);
    const end = Number(schedule.end_hour);
    if (!isHour(start) || !isHour(end) || start === end) problems.push('schedule_hours');
  }

  const models = draft.models;
  if (!models || !MODEL_MODES.includes(models.mode)) {
    problems.push('models');
  } else if (models.mode === 'manual_pinned') {
    const ids = Array.isArray(models.pinned_model_ids) ? models.pinned_model_ids : null;
    if (!ids || ids.length > MAX_PINNED_MODELS || ids.some((id) => !MODEL_ID.test(id))) problems.push('models');
  }

  return [...new Set(problems)];
}

// The body the Worker expects. Fields the page does not show (thermal limits, the AC rule) keep the
// values the Worker sent, so saving here does not reset them.
export function buildResourceSettingsBody(draft) {
  const problems = validateResourceDraft(draft);
  if (problems.length > 0) throw new Error(`Invalid resource settings: ${problems.join(', ')}`);

  const protection = draft.protection;
  const schedule = protection.schedule.mode === 'time_window'
    ? { mode: 'time_window', start_hour: Number(protection.schedule.start_hour), end_hour: Number(protection.schedule.end_hour) }
    : { mode: protection.schedule.mode };
  const models = draft.models.mode === 'manual_pinned'
    ? { mode: 'manual_pinned', pinned_model_ids: [...draft.models.pinned_model_ids] }
    : { mode: 'auto_recommended' };

  return {
    protection: {
      ...protection,
      schedule,
      max_cpu_percent: Number(protection.max_cpu_percent),
      max_vram_percent: Number(protection.max_vram_percent),
      max_disk_gb: Number(protection.max_disk_gb),
      max_upload_mbps: Number(protection.max_upload_mbps),
      max_download_mbps: Number(protection.max_download_mbps),
    },
    models,
  };
}

export function buildResourceSettingsRequest(base, token, draft) {
  if (!String(token || '').trim()) throw new Error('A signed-in session is required');
  const options = { method: 'GET', headers: { Authorization: `Bearer ${token.trim()}` } };
  if (draft) {
    options.method = 'POST';
    options.headers['Content-Type'] = 'application/json';
    options.body = JSON.stringify(buildResourceSettingsBody(draft));
  }
  return { url: `${String(base || '').replace(/\/+$/, '')}/api/resource-settings`, options };
}

// The editable copy of the settings the Worker reports. Editing this copy never changes the view.
export function draftFromView(view) {
  const settings = view?.settings;
  if (!settings?.protection || !settings?.models) return null;
  return {
    protection: structuredClone(settings.protection),
    models: structuredClone(settings.models),
  };
}

// The Worker stops at the first matching rule. These are the rule names the Worker reports today.
export function pausedReasonKey(reason) {
  const text = String(reason || '');
  if (text.startsWith('on_battery_power')) return 'Paused: the computer is on battery power';
  if (text.startsWith('battery_below_minimum_')) return 'Paused: the battery is below the minimum charge';
  if (text.startsWith('outside_schedule_window_')) return 'Paused: outside the chosen time window';
  if (text.startsWith('fullscreen_foreground_active')) return 'Paused: a full-screen app is in front';
  if (text.startsWith('external_gpu_busy_')) return 'Paused: another app is using the GPU';
  if (text.startsWith('vram_limit_pct')) return 'Paused: VRAM is at the set limit';
  if (text.includes('overtemp') || text.includes('thermal')) return 'Paused: the computer is too hot';
  return 'Paused by a protection rule';
}

export function resourceStatusView(view) {
  if (!view) return { paused: false, statusKey: 'Limits are unavailable.' };
  if (view.accepts_tasks === true) {
    const statusKey = view.throttle_reason ? 'Accepting less work: the computer is warm' : 'Accepting new work';
    return { paused: false, statusKey };
  }
  return { paused: true, statusKey: pausedReasonKey(view.paused_reason) };
}

// The number of CPU threads a CPU limit allows on this computer. Same rule as the Worker.
export function threadsForCpuLimit(maxCpuPercent, cores) {
  const total = Math.max(1, Math.floor(Number(cores) || 1));
  const percent = Math.min(100, Math.max(0, Number(maxCpuPercent) || 0));
  return Math.min(total, Math.max(1, Math.floor((total * percent + 50) / 100)));
}

// One row per catalog model. A model that is not on this computer yet can be chosen: the Worker downloads it
// from peers when hosting starts, and the row says so through its state.
export function modelRows(view) {
  const models = Array.isArray(view?.models) ? view.models : [];
  return models.map((model) => ({
    id: String(model.model_id || ''),
    family: String(model.family || model.model_id || ''),
    name: String(model.display_name || model.model_id || ''),
    sizeMb: Number(model.size_mb) || 0,
    quantization: String(model.quantization || ''),
    artifactFormat: String(model.artifact_format || ''),
    maxOutputTokens: Number.isInteger(model.max_output_tokens) ? model.max_output_tokens : null,
    contextSize: Number.isInteger(model.context_size) ? model.context_size : null,
    available: model.available === true,
    hosted: model.hosted === true,
    state: String(model.state || ''),
    stateDetail: String(model.state_detail || ''),
  }));
}

// The page's words for a model's state. A state the page does not know shows nothing.
export const MODEL_STATE_KEYS = {
  not_downloaded: 'Not downloaded yet',
  downloading: 'Downloading from peers',
  loading: 'Starting the model',
  hosted: 'Hosted now',
  failed: 'Could not start',
  skipped: 'Another size of this model is hosted',
  waiting: 'Too large for this computer alone. Waiting for more of your Workers',
  shared: 'Running together with your other Workers',
};

export function modelStateKey(state) {
  return Object.hasOwn(MODEL_STATE_KEYS, state) ? MODEL_STATE_KEYS[state] : '';
}

// Which backend module runs the models on this computer, as one line. The engine and device are data, not words
// the page translates.
export function backendLabel(backend) {
  if (!backend || !backend.backend_id) return '';
  const engine = [backend.engine, backend.engine_version].filter(Boolean).join(' ');
  const device = backend.device_class || 'cpu';
  return [backend.display_name || backend.backend_id, engine ? `(${engine}, ${device})` : `(${device})`].join(' ');
}

export function isUnenforcedLimit(view, field) {
  const limits = Array.isArray(view?.unapplied_limits) ? view.unapplied_limits : [];
  return limits.includes(unenforcedLimitName(field));
}

// The Worker names the limits it does not enforce by resource, not by setting field.
export function unenforcedLimitName(field) {
  if (field === 'max_vram_percent') return 'vram';
  if (field === 'max_disk_gb') return 'disk';
  if (field === 'max_upload_mbps' || field === 'max_download_mbps') return 'bandwidth';
  return '';
}

export function toggleModel(pinnedModelIds, modelId, selected) {
  const current = Array.isArray(pinnedModelIds) ? pinnedModelIds : [];
  if (selected) return current.includes(modelId) ? [...current] : [...current, modelId];
  return current.filter((id) => id !== modelId);
}

// Pins or unpins one size of a model. A Worker hosts one size of each model, so pinning a size unpins the other
// sizes of its family. `rows` are the rows the page shows (see modelRows).
export function chooseModel(pinnedModelIds, modelId, selected, rows) {
  const current = Array.isArray(pinnedModelIds) ? pinnedModelIds : [];
  if (!selected) return current.filter((id) => id !== modelId);
  const family = rows.find((row) => row.id === modelId)?.family;
  const isOtherSizeOfFamily = (id) => id !== modelId && rows.some((row) => row.id === id && row.family === family);
  return [...current.filter((id) => id !== modelId && !isOtherSizeOfFamily(id)), modelId];
}

// The page says so when no temperature can be read: the thermal rules cannot apply then.
export function temperatureNotice(view) {
  return view?.temperature_detected === false ? 'Temperature not detected' : '';
}

// What the page says under a limit that is not in force. "Not applicable": the limit cannot
// apply to this Worker (the VRAM limit without a GPU). "Not enforced yet": it can apply, but the
// Worker does not enforce it yet. Nothing otherwise. An older Worker that does not report
// `gpu_present` is treated as having a GPU.
export function limitNotice(view, field) {
  if (field === 'max_vram_percent' && view?.gpu_present === false) return 'Not applicable';
  return isUnenforcedLimit(view, field) ? 'Not enforced yet' : '';
}
