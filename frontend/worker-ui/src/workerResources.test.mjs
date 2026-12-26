import test from 'node:test';
import assert from 'node:assert/strict';
import {
  backendLabel,
  buildResourceSettingsBody,
  buildResourceSettingsRequest,
  chooseModel,
  draftFromView,
  isUnenforcedLimit,
  limitNotice,
  modelRows,
  modelStateKey,
  pausedReasonKey,
  resourceStatusView,
  threadsForCpuLimit,
  toggleModel,
  temperatureNotice,
  validateResourceDraft,
} from './workerResources.mjs';

// The shape the Worker returns from GET /api/resource-settings (ResourceSettingsView).
function sampleView(overrides = {}) {
  return {
    success: true,
    settings: {
      protection: {
        schedule: { mode: 'always' },
        max_cpu_percent: 50,
        max_vram_percent: 80,
        max_disk_gb: 30,
        max_upload_mbps: 100,
        max_download_mbps: 200,
        yield_on_fullscreen: true,
        yield_external_gpu_util_pct: 65,
        thermal_throttle_cpu_c: 80,
        thermal_pause_cpu_c: 90,
        thermal_throttle_gpu_c: 78,
        thermal_pause_gpu_c: 86,
        max_battery_temp_c: 40,
        min_battery_pct: 35,
        require_ac_power: false,
      },
      models: { mode: 'manual_pinned', pinned_model_ids: ['smollm2-360m-instruct-q8_0'] },
    },
    accepts_tasks: true,
    paused_reason: null,
    cpu_cores: 8,
    cpu_threads: 4,
    model_host_running: true,
    models: [
      {
        model_id: 'smollm2-360m-instruct-q8_0', family: 'smollm2-360m-instruct', display_name: 'SmolLM2 360M',
        quantization: 'Q8_0', artifact_format: 'gguf', context_length: 8192, size_mb: 370, ram_mb: 800,
        max_output_tokens: 4096, context_size: 6144, available: true, hosted: true, state: 'hosted', state_detail: '',
      },
      {
        model_id: 'smollm2-360m-instruct-q4_k_m', family: 'smollm2-360m-instruct', display_name: 'SmolLM2 360M',
        quantization: 'Q4_K_M', artifact_format: 'gguf', context_length: 8192, size_mb: 230, ram_mb: 500,
        max_output_tokens: null, context_size: null, available: false, hosted: false, state: 'skipped', state_detail: '',
      },
      {
        model_id: 'qwen-7b', family: 'qwen-7b', display_name: 'Qwen 7B', quantization: 'Q4_K_M', artifact_format: 'gguf',
        context_length: 32768, size_mb: 4500, ram_mb: 9000, max_output_tokens: null, context_size: null,
        available: false, hosted: false, state: 'not_downloaded', state_detail: '',
      },
    ],
    backend: { backend_id: 'llamacpp-cpu', display_name: 'llama.cpp CPU', engine: 'llama.cpp', engine_version: 'b12110', device_class: 'cpu' },
    unapplied_limits: [],
    ...overrides,
  };
}

test('a draft from the Worker is valid and keeps its values', () => {
  const draft = draftFromView(sampleView());
  assert.deepEqual(validateResourceDraft(draft), []);
});

test('the draft is a copy, so editing it never changes the view', () => {
  const view = sampleView();
  const draft = draftFromView(view);
  draft.protection.max_cpu_percent = '90';
  draft.models.pinned_model_ids.push('other');
  assert.equal(view.settings.protection.max_cpu_percent, 50);
  assert.deepEqual(view.settings.models.pinned_model_ids, ['smollm2-360m-instruct-q8_0']);
});

test('limits outside their ranges are refused, and so are fractions', () => {
  const draft = draftFromView(sampleView());
  draft.protection.max_cpu_percent = 4;
  assert.deepEqual(validateResourceDraft(draft), ['limits']);
  draft.protection.max_cpu_percent = 50.5;
  assert.deepEqual(validateResourceDraft(draft), ['limits']);
  draft.protection.max_cpu_percent = 50;
  draft.protection.max_disk_gb = 1001;
  assert.deepEqual(validateResourceDraft(draft), ['limits']);
});

test('a time window needs two different hours', () => {
  const draft = draftFromView(sampleView());
  draft.protection.schedule = { mode: 'time_window', start_hour: 9, end_hour: 9 };
  assert.deepEqual(validateResourceDraft(draft), ['schedule_hours']);
  draft.protection.schedule = { mode: 'time_window', start_hour: 22, end_hour: 7 };
  assert.deepEqual(validateResourceDraft(draft), []);
  draft.protection.schedule = { mode: 'idle_only' };
  assert.deepEqual(validateResourceDraft(draft), ['schedule']);
});

test('a manually chosen model id must be a plain catalog id', () => {
  const draft = draftFromView(sampleView());
  draft.models.pinned_model_ids = ['../escape'];
  assert.deepEqual(validateResourceDraft(draft), ['models']);
  draft.models = { mode: 'auto_recommended' };
  assert.deepEqual(validateResourceDraft(draft), []);
});

test('the body matches what the Worker expects and keeps the fields the page does not show', () => {
  const draft = draftFromView(sampleView());
  draft.protection.max_cpu_percent = '60';
  draft.protection.schedule = { mode: 'time_window', start_hour: '22', end_hour: '7' };
  const body = buildResourceSettingsBody(draft);
  assert.equal(body.protection.max_cpu_percent, 60);
  assert.deepEqual(body.protection.schedule, { mode: 'time_window', start_hour: 22, end_hour: 7 });
  assert.equal(body.protection.thermal_pause_cpu_c, 90);
  assert.equal(body.protection.min_battery_pct, 35);
  assert.deepEqual(body.models, { mode: 'manual_pinned', pinned_model_ids: ['smollm2-360m-instruct-q8_0'] });
});

test('an automatic model choice and an always schedule serialize with serde tags', () => {
  const draft = draftFromView(sampleView());
  draft.models = { mode: 'auto_recommended' };
  const body = buildResourceSettingsBody(draft);
  assert.deepEqual(body.models, { mode: 'auto_recommended' });
  assert.deepEqual(body.protection.schedule, { mode: 'always' });
  draft.protection.schedule = { mode: 'ac_power_only' };
  assert.deepEqual(buildResourceSettingsBody(draft).protection.schedule, { mode: 'ac_power_only' });
});

test('an invalid draft cannot be turned into a request', () => {
  const draft = draftFromView(sampleView());
  draft.protection.max_upload_mbps = 0;
  assert.throws(() => buildResourceSettingsBody(draft), /Invalid resource settings/);
});

test('reads use GET and saves use POST with a JSON body and the bearer token', () => {
  const read = buildResourceSettingsRequest('http://127.0.0.1:18080/', 'token-1');
  assert.equal(read.url, 'http://127.0.0.1:18080/api/resource-settings');
  assert.equal(read.options.method, 'GET');
  assert.equal(read.options.headers.Authorization, 'Bearer token-1');
  assert.equal(read.options.body, undefined);

  const save = buildResourceSettingsRequest('http://127.0.0.1:18080', 'token-1', draftFromView(sampleView()));
  assert.equal(save.options.method, 'POST');
  assert.equal(save.options.headers['Content-Type'], 'application/json');
  assert.equal(JSON.parse(save.options.body).protection.max_cpu_percent, 50);
});

test('a request without a session is refused', () => {
  assert.throws(() => buildResourceSettingsRequest('http://127.0.0.1:18080', '  '), /signed-in session/);
});

test('pause reasons from the Worker map to readable keys', () => {
  assert.equal(pausedReasonKey('on_battery_power'), 'Paused: the computer is on battery power');
  assert.equal(pausedReasonKey('battery_below_minimum_20%'), 'Paused: the battery is below the minimum charge');
  assert.equal(pausedReasonKey('outside_schedule_window_22h_07h'), 'Paused: outside the chosen time window');
  assert.equal(pausedReasonKey('fullscreen_foreground_active'), 'Paused: a full-screen app is in front');
  assert.equal(pausedReasonKey('cpu_overtemp_91.0C'), 'Paused: the computer is too hot');
  assert.equal(pausedReasonKey('something_new'), 'Paused by a protection rule');
});

test('the status line shows accepting work, or the pause', () => {
  assert.deepEqual(resourceStatusView(sampleView()), { paused: false, statusKey: 'Accepting new work' });
  assert.deepEqual(resourceStatusView(sampleView({ throttle_reason: 'gpu_thermal_throttle' })), {
    paused: false,
    statusKey: 'Accepting less work: the computer is warm',
  });
  const paused = resourceStatusView(sampleView({ accepts_tasks: false, paused_reason: 'on_battery_power' }));
  assert.equal(paused.paused, true);
  assert.equal(paused.statusKey, 'Paused: the computer is on battery power');
  assert.equal(resourceStatusView(null).statusKey, 'Limits are unavailable.');
});

test('a CPU limit maps to the thread count the Worker uses', () => {
  assert.equal(threadsForCpuLimit(50, 8), 4);
  assert.equal(threadsForCpuLimit(100, 8), 8);
  assert.equal(threadsForCpuLimit(5, 8), 1);
  assert.equal(threadsForCpuLimit(0, 8), 1);
  assert.equal(threadsForCpuLimit(50, 0), 1);
});

test('model rows show the family, quantization, output and context limits, state, and whether the file is on disk', () => {
  const rows = modelRows(sampleView());
  assert.deepEqual(rows[0], {
    id: 'smollm2-360m-instruct-q8_0',
    family: 'smollm2-360m-instruct',
    name: 'SmolLM2 360M',
    sizeMb: 370,
    quantization: 'Q8_0',
    artifactFormat: 'gguf',
    maxOutputTokens: 4096,
    contextSize: 6144,
    available: true,
    hosted: true,
    state: 'hosted',
    stateDetail: '',
  });
  assert.equal(rows[1].state, 'skipped');
  assert.equal(rows[2].available, false);
  assert.equal(rows[2].maxOutputTokens, null, 'a model that is not hosted has no output limit yet');
  assert.equal(rows[2].contextSize, null, 'a model that is not hosted has no window yet');
  assert.equal(rows[2].state, 'not_downloaded');
  assert.deepEqual(modelRows(null), []);
});

test('pinning one size of a model unpins the other sizes of its family', () => {
  const rows = modelRows(sampleView());
  assert.deepEqual(
    chooseModel(['qwen-7b'], 'smollm2-360m-instruct-q4_k_m', true, rows),
    ['qwen-7b', 'smollm2-360m-instruct-q4_k_m'],
  );
  assert.deepEqual(
    chooseModel(['smollm2-360m-instruct-q8_0', 'qwen-7b'], 'smollm2-360m-instruct-q4_k_m', true, rows),
    ['qwen-7b', 'smollm2-360m-instruct-q4_k_m'],
  );
  assert.deepEqual(
    chooseModel(['smollm2-360m-instruct-q4_k_m', 'qwen-7b'], 'smollm2-360m-instruct-q4_k_m', false, rows),
    ['qwen-7b'],
  );
  assert.deepEqual(chooseModel(undefined, 'qwen-7b', true, rows), ['qwen-7b']);
});

test('each model state has a words key, and an unknown state shows nothing', () => {
  assert.equal(modelStateKey('not_downloaded'), 'Not downloaded yet');
  assert.equal(modelStateKey('downloading'), 'Downloading from peers');
  assert.equal(modelStateKey('hosted'), 'Hosted now');
  assert.equal(modelStateKey('failed'), 'Could not start');
  assert.equal(modelStateKey('skipped'), 'Another size of this model is hosted');
  assert.equal(modelStateKey('waiting'), 'Too large for this computer alone. Waiting for more of your Workers');
  assert.equal(modelStateKey('shared'), 'Running together with your other Workers');
  assert.equal(modelStateKey('toString'), '', 'inherited object keys are not states');
  assert.equal(modelStateKey('something-new'), '');
});

test('the backend line names the module, its engine version, and the device it runs on', () => {
  assert.equal(backendLabel(sampleView().backend), 'llama.cpp CPU (llama.cpp b12110, cpu)');
  assert.equal(backendLabel(null), '');
  assert.equal(
    backendLabel({ backend_id: 'llamacpp-cuda', display_name: 'llama.cpp CUDA', device_class: 'nvidia_gpu' }),
    'llama.cpp CUDA (nvidia_gpu)',
  );
});

test('the page marks exactly the limits the Worker reports as not applied', () => {
  const view = sampleView({ unapplied_limits: ['vram', 'disk', 'bandwidth'] });
  assert.equal(isUnenforcedLimit(view, 'max_vram_percent'), true);
  assert.equal(isUnenforcedLimit(view, 'max_disk_gb'), true);
  assert.equal(isUnenforcedLimit(view, 'max_upload_mbps'), true);
  assert.equal(isUnenforcedLimit(view, 'max_download_mbps'), true);
  assert.equal(isUnenforcedLimit(view, 'max_cpu_percent'), false);
  // When the Worker reports nothing unapplied, no limit is marked.
  assert.equal(isUnenforcedLimit(sampleView({ unapplied_limits: [] }), 'max_upload_mbps'), false);
});

test('choosing and unchoosing a model keeps the list free of duplicates', () => {
  assert.deepEqual(toggleModel(['a'], 'b', true), ['a', 'b']);
  assert.deepEqual(toggleModel(['a', 'b'], 'a', true), ['a', 'b']);
  assert.deepEqual(toggleModel(['a', 'b'], 'a', false), ['b']);
  assert.deepEqual(toggleModel(undefined, 'a', true), ['a']);
});

test('the settings page names a missing temperature reading', () => {
  assert.equal(temperatureNotice({ temperature_detected: false }), 'Temperature not detected');
  assert.equal(temperatureNotice({ temperature_detected: true }), '');
  assert.equal(temperatureNotice(undefined), '');
});

test('a limit that cannot apply on this Worker is marked not applicable, not unenforced', () => {
  assert.equal(limitNotice(sampleView({ gpu_present: false }), 'max_vram_percent'), 'Not applicable');
  assert.equal(
    limitNotice(sampleView({ gpu_present: true, unapplied_limits: ['vram', 'disk', 'bandwidth'] }), 'max_vram_percent'),
    'Not enforced yet',
  );
  assert.equal(
    limitNotice(sampleView({ gpu_present: false, unapplied_limits: ['disk'] }), 'max_disk_gb'),
    'Not enforced yet',
  );
  assert.equal(limitNotice(sampleView({ unapplied_limits: [] }), 'max_disk_gb'), '');
});
