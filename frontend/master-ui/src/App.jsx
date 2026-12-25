import { useCallback, useEffect, useRef, useState } from 'react';
import {
  Activity,
  CheckCircle2,
  CircleDollarSign,
  Copy,
  Download,
  FileText,
  LogOut,
  Moon,
  Play,
  RefreshCw,
  Send,
  Sun,
  MessageSquare,
  KeyRound,
  Layers,
  Workflow,
} from 'lucide-react';
import { LlmChatPanel } from './LlmChatPanel.jsx';
import { JobsPanel } from './JobsPanel.jsx';
import { TokensPanel } from './TokensPanel.jsx';
import { SavedOutputs } from './SavedOutputs.jsx';
import { PipelineRunCard } from './PipelineRunCard.jsx';
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from '@/components/ui/alert-dialog';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Separator } from '@/components/ui/separator';
import { Skeleton } from '@/components/ui/skeleton';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';
import { Textarea } from '@/components/ui/textarea';
import { cn } from '@/lib/shadcn-utils';
import './console.css';
import { LocaleSelect, useLocale } from './LocaleProvider.jsx';
import { errorMessage, failureStatus, localeError, message } from './locale.mjs';
import { artifactFilenameFromContentDisposition } from './artifactDownloadPolicy.mjs';
import {
  clearStoredSession,
  readStoredSession,
  saveStoredSession,
  shouldLogoutForUnauthorizedRequest,
} from './authSession.mjs';
import {
  WEBSITE_SIGN_IN_DISABLED_CODE,
  parseMasterSignInStart,
  pollMasterSignIn,
} from './masterSignIn.mjs';
import { createTaskId, validateTaskId } from './taskIdPolicy.mjs';
import {
  isManagedGpuResult,
  isManagedLogGuidanceResult,
  taskListResponseError,
  taskResponseError,
} from './taskResponsePolicy.mjs';
import { normalizeTaskObservability } from './taskObservability.mjs';
import { waitingForWorkersMessage } from './taskWaitingPolicy.mjs';
import { SUBMIT_TEMPLATES } from './submitTemplates.mjs';
import {
  DRY_RUN_PATH,
  capToFill,
  dryRunRequest,
  dryRunSignature,
  estimateWarnings,
  interpretDryRun,
  sendBlockReason,
  suggestedCap,
} from './dryRunPolicy.mjs';
import {
  QUOTE_PATH,
  resourceFields,
  resourcePriceFromQuote,
  resourceQuoteRequest,
  encodeWasm,
  runtimeOf,
  WASM_MAX_BYTES,
} from './taskRequest.mjs';
import { OUTPUT_PREVIEW_CHARS, taskOutputFilename, taskOutputView } from './taskOutputView.mjs';
import { createBalanceRefreshController, parseCptBalance } from './accountBalance.mjs';
import { readThemePreference, saveThemePreference } from './themePreference.mjs';
import {
  createRequestTimeout,
  createStartupStatusController,
  createTokenSetupController,
  getTaskListView,
} from './startupOrchestrator.mjs';

function toNumber(value) {
  const parsed = Number(value);
  return Number.isFinite(parsed) ? parsed : 0;
}

const SESSION_KEY = 'hivemind.master.session.v1';
const API_REQUEST_TIMEOUT_MS = 20_000;
const COLD_NETWORK_REQUEST_TIMEOUT_MS = 90_000;
const ARTIFACT_REQUEST_TIMEOUT_MS = 60_000;
// The Master stops a dry run after 10 seconds, so the request is given longer than that.
const DRY_RUN_REQUEST_TIMEOUT_MS = 30_000;

function SummaryCard({ icon: Icon, label, value, caption }) {
  return (
    <Card className="summary-card">
      <CardContent className="summary-card-content">
        <div className="summary-card-label">
          <span>{label}</span>
          <Icon aria-hidden="true" className="size-4 text-muted-foreground" />
        </div>
        <div className="summary-card-value">{value}</div>
        <p className="summary-card-caption">{caption}</p>
      </CardContent>
    </Card>
  );
}

// The answer of a dry run, shown under the source it was made for.
function DryRunResult({ view, maxCpt, balance, onUseCap }) {
  const { t } = useLocale();
  if (view.kind === 'busy') {
    return <p className="dry-run-note" role="status">{t("The Master is running its maximum number of dry runs. Try again in a moment.")}</p>;
  }
  if (view.kind === 'rejected') {
    return <p className="field-error" role="alert">{t('Dry run failed: {detail}', { detail: view.detail })}</p>;
  }
  if (view.kind === 'limit') {
    return (
      <p className="dry-run-note" role="status">
        {t(view.cause === 'timed_out'
          ? 'The dry run stopped at its own time limit before the function finished. That says nothing about the price; set the charge cap yourself.'
          : 'The dry run stopped at its own usage limit before the function finished. That says nothing about the price; set the charge cap yourself.')}
      </p>
    );
  }
  if (view.kind === 'program-error') {
    let position = '';
    if (view.line !== null) {
      position = view.column === null
        ? message(' (line {line})', { line: view.line })
        : message(' (line {line}, column {column})', { line: view.line, column: view.column });
    }
    return (
      <p className="field-error" role="alert">
        {t('The function failed: {code}: {detail}{position}', { code: { raw: view.code }, detail: { raw: view.detail }, position })}
      </p>
    );
  }
  const warnings = estimateWarnings({
    requiredMaxCpt: view.requiredMaxCpt,
    resourcePriceCpt: view.resourcePriceCpt,
    maxCpt,
    balance,
  });
  const cap = suggestedCap(view);
  return (
    <div className="dry-run-result" role="status">
      <div className="dry-run-output">
        <strong>{t("Output preview")}</strong>
        <pre>{view.output ? view.output : t("(The function produced no output)")}</pre>
        {view.outputTruncated ? (
          <p className="task-note">{t('The output is {bytes} bytes; only the first part is shown here.', { bytes: view.outputBytes })}</p>
        ) : null}
        {view.exceedsConsensusLimit ? (
          <p className="field-error" role="alert">
            {t('This output is larger than the {bytes}-byte limit for a consensus result, so Workers cannot report it.', { bytes: view.consensusLimitBytes ?? '' })}
          </p>
        ) : null}
      </div>
      <p className="dry-run-price">
        {t('Each replica uses {usage} units. {replicas} replicas use {reserved} CPT, plus a {fee} CPT platform fee: {required} CPT in total.', {
          usage: view.usageUnits,
          replicas: view.replicaCount,
          reserved: view.reservedUsageCpt,
          fee: view.platformFeeCpt,
          required: view.requiredMaxCpt,
        })}
      </p>
      {view.replicaCountIsDefault ? (
        <p className="task-note">{t('{replicas} replicas is the network default.', { replicas: view.replicaCount })}</p>
      ) : null}
      {cap > view.requiredMaxCpt ? (
        <p className="dry-run-note">{t('The computer requirements you chose are priced at {price} CPT, which is more than the total above, so the charge cap must be at least {price} CPT.', { price: cap })}</p>
      ) : null}
      {warnings.map((warning, index) => (
        <p key={index} className="field-error" role="alert">{t(warning)}</p>
      ))}
      <div className="dry-run-actions">
        <Button type="button" size="sm" onClick={() => onUseCap(cap)} disabled={Number(maxCpt) === cap}>
          {t('Use {required} CPT as the charge cap', { required: cap })}
        </Button>
      </div>
      {view.interpreter ? (
        <p className="task-note">{t('Estimated with interpreter {digest}. Workers on a different interpreter can report different usage.', { digest: view.interpreter })}</p>
      ) : null}
    </div>
  );
}

export default function MasterApp() {
  const { t } = useLocale();
  const apiBase = String(import.meta.env.VITE_API_BASE || '').trim().replace(/\/$/, '');

  const [username, setUsername] = useState('');
  const [token, setToken] = useState('');
  const [status, setStatus] = useState('Please log in to manage tasks');
  const [startupStatus, setStartupStatus] = useState({ state: 'checking', phase: 'starting' });
  const [sessionReady, setSessionReady] = useState(false);
  const [setupPhase, setSetupPhase] = useState('');
  const [setupErrorPhase, setSetupErrorPhase] = useState('');
  const [setupRetry, setSetupRetry] = useState(0);
  const [loadedTasksToken, setLoadedTasksToken] = useState('');
  const [tasksLoadError, setTasksLoadError] = useState('');
  const [loginLoading, setLoginLoading] = useState(false);
  const [signInUrl, setSignInUrl] = useState('');
  const [submitLoading, setSubmitLoading] = useState(false);
  const [logLoading, setLogLoading] = useState(null);
  const [resultLoading, setResultLoading] = useState(null);
  const [cancelLoading, setCancelLoading] = useState(null);
  const [downloadLoading, setDownloadLoading] = useState(null);
  const [lastRefresh, setLastRefresh] = useState(null);
  const [balance, setBalance] = useState(null);
  const [balanceError, setBalanceError] = useState('');
  // A compiled program chosen as a file. While there is one, it is the program instead of the text.
  const [wasmProgram, setWasmProgram] = useState(null);
  const [sourceError, setSourceError] = useState(null);
  const vpnReadyToken = useRef('');
  const tokenRef = useRef('');
  const balanceRefresh = useRef(null);
  const startupController = useRef(null);
  const setupController = useRef(null);
  const signInController = useRef(null);
  const startupEffectEpoch = useRef(0);
  const sessionApplied = useRef(false);

  const [taskId, setTaskId] = useState('');
  const [taskSource, setTaskSource] = useState('');
  const [taskInput, setTaskInput] = useState('');
  const [cpuScore, setCpuScore] = useState(0);
  const [gpuScore, setGpuScore] = useState(0);
  const [memoryGb, setMemoryGb] = useState(0);
  const [gpuMemoryGb, setGpuMemoryGb] = useState(0);
  const [storageGb, setStorageGb] = useState(0);
  const [hostCount, setHostCount] = useState(1);
  const [maxCpt, setMaxCpt] = useState(0);
  const [templateId, setTemplateId] = useState('');
  // The answer is kept with the exact source and input it was made for.
  const [dryRun, setDryRun] = useState(null);
  const [dryRunLoading, setDryRunLoading] = useState(false);
  const resourceValues = { cpuScore, gpuScore, memoryGb, gpuMemoryGb, storageGb, hostCount };
  const currentDryRunSignature = useRef('');
  const program = wasmProgram ? wasmProgram.source : taskSource;
  currentDryRunSignature.current = dryRunSignature(program, taskInput, resourceValues);

  const [tasks, setTasks] = useState([]);
  const [selectedTask, setSelectedTask] = useState('');
  const [taskLog, setTaskLog] = useState('');
  const [taskResult, setTaskResult] = useState('');
  const [activeTab, setActiveTab] = useState('tasks');
  const [pendingCancel, setPendingCancel] = useState(null);
  const [theme, setTheme] = useState(readThemePreference);
  const cancelConfirmationInFlight = useRef(false);

  async function readJson(res) {
    const text = await res.text();
    if (!text) return {};
    try {
      return JSON.parse(text);
    } catch {
      return {};
    }
  }

  // The panels refresh from effects, so they need a function whose identity never changes.
  const apiRef = useRef(null);
  const panelApi = useCallback((...args) => apiRef.current(...args), []);
  apiRef.current = api;

  async function api(method, path, body, authToken = token, parentSignal, timeoutMs = API_REQUEST_TIMEOUT_MS) {
    const headers = {};
    if (authToken) headers.Authorization = `Bearer ${authToken}`;
    if (body !== undefined && !(body instanceof FormData)) {
      headers['Content-Type'] = 'application/json';
    }

    const request = createRequestTimeout(parentSignal, timeoutMs);
    let res;
    let data;
    try {
      res = await fetch(`${apiBase}${path}`, {
        method,
        headers,
        body: body instanceof FormData ? body : body !== undefined ? JSON.stringify(body) : undefined,
        signal: request.signal,
      });
      data = await readJson(res);
    } catch {
      if (request.didTimeout()) {
        throw localeError(method === 'GET'
          ? 'The request timed out. Please try again.'
          : 'The request timed out; its outcome may be unknown. It was not retried.');
      }
      if (parentSignal?.aborted) throw localeError('Request cancelled');
      throw localeError(method === 'GET'
        ? 'Hivemind could not be reached. Check your connection and try again.'
        : 'The connection dropped; the request outcome may be unknown. It was not retried.');
    } finally {
      request.dispose();
    }

    if (!res.ok) {
      if (res.status === 401) {
        if (path === '/api/login' && !authToken) {
          throw localeError('Username or password was not accepted.');
        }
        if (shouldLogoutForUnauthorizedRequest(authToken, tokenRef.current)) {
          logout(failureStatus('Session expired. Please log in again.'));
        }
        throw localeError('Session expired. Please log in again.');
      }
      if (res.status >= 500) {
        throw localeError('Server error ({status}). Please try again later.', { status: res.status });
      }
    }
    return { ok: res.ok, status: res.status, data };
  }

  if (!startupController.current) {
    startupController.current = createStartupStatusController({
      checkStatus: async (signal) => {
        const response = await api('GET', '/api/startup-status', undefined, '', signal);
        if (!response.ok && response.status === 404) return { legacy: true };
        if (!response.ok) throw localeError('Startup status is not available yet');
        return response;
      },
      onState: setStartupStatus,
    });
  }

  async function refreshTasks(authToken = token, signal) {
    if (!authToken) return false;
    const { data } = await api('GET', '/api/tasks', undefined, authToken, signal);
    if (tokenRef.current !== authToken) return false;
    const failureMessage = taskListResponseError(data);
    if (failureMessage) throw failureMessage;

    setTasks(data.tasks);
    setLoadedTasksToken(authToken);
    setTasksLoadError('');
    return true;
  }

  function getBalanceRefreshController() {
    if (!balanceRefresh.current) {
      balanceRefresh.current = createBalanceRefreshController({
        loadBalance: async (authToken) => {
          const { ok, data } = await api('GET', '/api/balance', undefined, authToken);
          if (!ok || data.success === false) {
            throw new Error(data.message || data.status_message || 'Failed to load account balance');
          }
          return parseCptBalance(data);
        },
        getCurrentToken: () => tokenRef.current,
        setBalance,
        setError: setBalanceError,
      });
    }
    return balanceRefresh.current;
  }

  function refreshBalance(authToken = token) {
    if (!authToken) return Promise.resolve(false);
    return getBalanceRefreshController().refresh(authToken);
  }

  function refreshBalanceAfterSubmit(authToken) {
    return getBalanceRefreshController().refreshAfter(authToken);
  }

  async function bootstrapVpn(authToken = token, signal) {
    if (!authToken) throw localeError('Login is required before VPN bootstrap');
    if (vpnReadyToken.current === authToken) return { success: true, state: 'ready' };

    const { ok, data } = await api(
      'POST',
      '/api/vpn/bootstrap',
      undefined,
      authToken,
      signal,
      COLD_NETWORK_REQUEST_TIMEOUT_MS,
    );
    const state = String(data.state || '').trim();
    if (!ok || !data.success || !['ready', 'disabled'].includes(state)) {
      throw localeError('The network is not ready. Please try again.');
    }
    if (signal?.aborted || tokenRef.current !== authToken) throw localeError('Request cancelled');
    vpnReadyToken.current = authToken;
    return data;
  }

  if (!setupController.current) {
    setupController.current = createTokenSetupController({
      bootstrapVpn,
      loadTasks: refreshTasks,
      getCurrentToken: () => tokenRef.current,
      onPhase: ({ token: activeToken, phase }) => {
        if (tokenRef.current !== activeToken) return;
        setSetupErrorPhase('');
        setSetupPhase(phase);
        setStatus(phase === 'connecting' ? 'Connecting to the network' : 'Loading your tasks');
        if (phase === 'tasks') setTasksLoadError('');
      },
      onSuccess: ({ token: activeToken }) => {
        if (tokenRef.current !== activeToken) return;
        setSetupPhase('');
        setSetupErrorPhase('');
        setStatus('Signed in and ready');
        setLastRefresh(Date.now());
      },
      onError: ({ token: activeToken, phase, error }) => {
        if (tokenRef.current !== activeToken) return;
        setSetupPhase('');
        setSetupErrorPhase(phase);
        setTasksLoadError(errorMessage(error, phase === 'tasks' ? 'Failed to load tasks' : 'Network connection failed'));
        setStatus(failureStatus('Connection failed: {detail}', { detail: errorMessage(error, 'Please try again.') }));
      },
    });
  }

  useEffect(() => {
    const root = document.documentElement;
    root.classList.toggle('dark', theme === 'dark');
    root.style.colorScheme = theme;
    saveThemePreference(theme);
  }, [theme]);

  useEffect(() => {
    document.getElementById('startup-fallback')?.remove();
    const epoch = ++startupEffectEpoch.current;
    void startupController.current.start();
    return () => {
      queueMicrotask(() => {
        if (startupEffectEpoch.current === epoch) startupController.current?.cancel();
      });
    };
  }, []);

  useEffect(() => {
    if (startupStatus.state !== 'ready' || sessionApplied.current) return;
    sessionApplied.current = true;
    const savedSession = readStoredSession(window.sessionStorage, SESSION_KEY);
    tokenRef.current = savedSession.token;
    setUsername(savedSession.username);
    setToken(savedSession.token);
    setStatus(savedSession.token ? 'Session restored' : 'Please log in to manage tasks');
    setSessionReady(true);
  }, [startupStatus.state]);

  // Leaving the page ends a sign-in that is still waiting for the website.
  useEffect(() => () => signInController.current?.abort(), []);

  useEffect(() => {
    if (!token) return undefined;
    const setup = setupController.current.acquire(token);
    return () => setup.release();
  }, [token, setupRetry]);

  useEffect(() => {
    if (!token || loadedTasksToken !== token) return undefined;
    const id = setInterval(() => {
      if (tokenRef.current !== token || vpnReadyToken.current !== token) return;
      refreshTasks(token).then((loaded) => {
        if (loaded && tokenRef.current === token) setLastRefresh(Date.now());
      }).catch((error) => {
        if (tokenRef.current === token) {
          setTasksLoadError(errorMessage(error, 'Failed to load tasks'));
        }
      });
    }, 5000);
    return () => clearInterval(id);
  }, [token, loadedTasksToken]);

  useEffect(() => {
    if (!token) {
      setBalance(null);
      setBalanceError('');
      return undefined;
    }

    let cancelled = false;
    const loadBalance = () => {
      if (!cancelled) void refreshBalance(token);
    };
    loadBalance();
    const id = setInterval(loadBalance, 30000);
    return () => {
      cancelled = true;
      clearInterval(id);
    };
  }, [token]);

  // The console has no password form. Sign-in happens on the Hivemind website, which hands the
  // session back to this console through the console's own control API.
  async function startWebSignIn(signal) {
    const request = createRequestTimeout(signal, COLD_NETWORK_REQUEST_TIMEOUT_MS);
    let res;
    let data;
    try {
      res = await fetch(`${apiBase}/api/auth/start`, { method: 'POST', signal: request.signal });
      data = await readJson(res);
    } catch {
      if (signal?.aborted) throw localeError('Request cancelled');
      if (request.didTimeout()) throw localeError('The request timed out. Please try again.');
      throw localeError('Hivemind could not be reached. Check your connection and try again.');
    } finally {
      request.dispose();
    }
    if (!res.ok) {
      if (data?.code === WEBSITE_SIGN_IN_DISABLED_CODE) {
        throw localeError('Website sign-in is not available on this Master, because it is not connected to the Hivemind website.');
      }
      throw localeError('Sign-in could not be started. Try again.');
    }
    return { authorizeUrl: parseMasterSignInStart(data), statusKey: String(data.status_key || '') };
  }

  async function handleSignIn() {
    if (loginLoading) return;
    const controller = new AbortController();
    signInController.current = controller;
    setLoginLoading(true);
    setSignInUrl('');
    setStatus('Opening the Hivemind website to sign in');
    setupController.current?.cancel();
    vpnReadyToken.current = '';
    tokenRef.current = '';
    balanceRefresh.current?.clear();
    setToken('');
    setTasks([]);
    setLoadedTasksToken('');
    setTasksLoadError('');
    setSetupPhase('');
    setSetupErrorPhase('');
    setBalance(null);
    setBalanceError('');

    try {
      const { authorizeUrl, statusKey } = await startWebSignIn(controller.signal);
      setSignInUrl(authorizeUrl);
      // The browser may block a window that opens after the start answer. The link on the page opens the same address.
      window.open(authorizeUrl, '_blank', 'noopener,noreferrer');
      setStatus('Waiting for you to authorize this console on the Hivemind website');
      const authorization = await pollMasterSignIn({
        readStatus: async ({ signal }) => (await api('GET', '/api/auth/status', undefined, statusKey, signal)).data,
        signal: controller.signal,
      });
      // The bearer JWT lives only in tab session storage: closing the Master
      // console discards it, so no reusable credential persists in the
      // browser profile.
      saveStoredSession(window.sessionStorage, SESSION_KEY, {
        token: authorization.token,
        username: authorization.username,
      });
      tokenRef.current = authorization.token;
      setToken(authorization.token);
      setUsername(authorization.username);
      setSignInUrl('');
    } catch (err) {
      if (!controller.signal.aborted) {
        setStatus(failureStatus('Login failed: {detail}', { detail: errorMessage(err) }));
      }
    } finally {
      if (signInController.current === controller) signInController.current = null;
      setLoginLoading(false);
    }
  }

  function cancelSignIn() {
    signInController.current?.abort();
    setSignInUrl('');
    setStatus('Sign-in cancelled');
  }

  function retrySetup() {
    setSetupErrorPhase('');
    setTasksLoadError('');
    setSetupRetry((attempt) => attempt + 1);
  }

  async function retryTaskRefresh() {
    if (!token) return;
    setTasksLoadError('');
    setStatus('Loading your tasks');
    try {
      await refreshTasks(token);
      if (tokenRef.current !== token) return;
      setLastRefresh(Date.now());
      setStatus('Tasks refreshed');
    } catch (error) {
      if (tokenRef.current !== token) return;
      setTasksLoadError(errorMessage(error, 'Failed to load tasks'));
      setStatus(failureStatus('Refresh failed: {detail}', { detail: errorMessage(error, 'Failed to load tasks') }));
    }
  }

  async function submitTask() {
    if (!token || loadedTasksToken !== token || !program.trim()) return;
    if (sendBlock) {
      setStatus(failureStatus('Submission failed: {detail}', { detail: sendBlock }));
      return;
    }
    setSubmitLoading(true);
    setStatus('Submitting task...');

    try {
      if (!program.trim()) {
        throw localeError('Function source is required');
      }
      if (!taskInput.trim()) {
        throw localeError('Input JSON is required');
      }
      try {
        JSON.parse(taskInput);
      } catch {
        throw localeError('Input must be valid JSON');
      }
      if (toNumber(maxCpt) <= 0) {
        throw localeError('Maximum total charge (CPT, including platform fee) must be greater than 0 for managed-function tasks');
      }

      const effectiveTaskId = taskId.trim() || createTaskId();
      if (!effectiveTaskId) {
        throw localeError('task_id is required');
      }
      const validatedTaskId = validateTaskId(effectiveTaskId);
      if (!validatedTaskId.ok) {
        throw localeError(validatedTaskId.message);
      }

      const body = {
        task_id: validatedTaskId.taskId,
        runtime: runtimeOf(program),
        task_source: program,
      };
      // hcode tasks carry their JSON input in the `torrent` field.
      if (taskInput.trim()) body.torrent = taskInput;
      Object.assign(body, resourceFields(resourceValues));
      if (maxCpt > 0) body.max_cpt = toNumber(maxCpt);

      const { data } = await api('POST', '/api/tasks', body);
      if (!data.success) {
        throw taskResponseError(data, 'The task was not accepted.', false);
      }

      setTaskId('');
      setTaskSource('');
      setWasmProgram(null);
      setTaskInput('');
      setSourceError(null);
      setTemplateId('');
      setDryRun(null);
      setStatus(message('Task submitted: {id}', { id: validatedTaskId.taskId }));
      void refreshBalanceAfterSubmit(token);
      if (tokenRef.current === token) {
        await refreshTasks();
        setLastRefresh(Date.now());
      }
    } catch (err) {
      setStatus(failureStatus('Submission failed: {detail}', { detail: errorMessage(err) }));
    } finally {
      setSubmitLoading(false);
    }
  }

  async function chooseProgram(file) {
    if (!file) return;
    const source = file.size > WASM_MAX_BYTES ? null : encodeWasm(new Uint8Array(await file.arrayBuffer()));
    if (!source) {
      setSourceError('Choose a WebAssembly program (.wasm) of at most 1 MiB.');
      return;
    }
    setWasmProgram({ name: file.name, source });
    setTemplateId('');
    setSourceError(null);
  }

  function applyTemplate(id) {
    setTemplateId(id);
    const template = SUBMIT_TEMPLATES.find((entry) => entry.id === id);
    if (!template) return;
    setTaskSource(template.source);
    setWasmProgram(null);
    setTaskInput(template.input);
    setSourceError(null);
    setDryRun(null);
  }

  // Runs the function once on the Master host and prices the task from its usage.
  async function runDryRun() {
    if (!token || loadedTasksToken !== token) return;
    const signature = dryRunSignature(program, taskInput, resourceValues);
    const refuse = (detail) => setDryRun({ signature, view: { kind: 'rejected', detail } });
    if (!program.trim()) { refuse(message('Function source is required')); return; }
    if (!taskInput.trim()) { refuse(message('Input JSON is required')); return; }
    try {
      JSON.parse(taskInput);
    } catch {
      refuse(message('Input must be valid JSON'));
      return;
    }
    setDryRunLoading(true);
    try {
      const { ok, status: httpStatus, data } = await api(
        'POST',
        DRY_RUN_PATH,
        dryRunRequest(program, taskInput),
        token,
        undefined,
        DRY_RUN_REQUEST_TIMEOUT_MS,
      );
      if (tokenRef.current !== token || currentDryRunSignature.current !== signature) return;
      let view = interpretDryRun({ ok, status: httpStatus, data });
      if (view.kind === 'quote') {
        // The Master refuses a cap below the price of the reserved resources, so that price
        // belongs in the answer. If it cannot be read the estimate is still shown without it.
        let resourcePriceCpt = null;
        try {
          resourcePriceCpt = resourcePriceFromQuote(await api(
            'POST',
            QUOTE_PATH,
            resourceQuoteRequest(program, taskInput, resourceValues),
          ));
        } catch {
          resourcePriceCpt = null;
        }
        if (tokenRef.current !== token || currentDryRunSignature.current !== signature) return;
        view = { ...view, resourcePriceCpt };
      }
      setDryRun({ signature, view });
      // Source/resources and the cap can change during either request. Read the
      // latest cap when React applies this update, never the pre-request value.
      setMaxCpt((currentCap) => {
        if (tokenRef.current !== token || currentDryRunSignature.current !== signature) return currentCap;
        return capToFill(view, currentCap) ?? currentCap;
      });
    } catch (err) {
      if (tokenRef.current === token && currentDryRunSignature.current === signature) {
        refuse(errorMessage(err, 'The Master did not accept the dry run.'));
      }
    } finally {
      setDryRunLoading(false);
    }
  }

  async function copyTaskOutput(task) {
    const output = typeof task?.output === 'string' ? task.output : '';
    if (!output) return;
    try {
      await window.navigator.clipboard.writeText(output);
      setStatus(message('Output copied'));
    } catch {
      setStatus(failureStatus('Could not copy the output. Use Save output instead.'));
    }
  }

  function saveTaskOutput(task) {
    const output = typeof task?.output === 'string' ? task.output : '';
    if (!output) return;
    const validatedTaskId = validateTaskId(task?.task_id || task?.TaskID || '');
    const filename = taskOutputFilename(validatedTaskId.ok ? validatedTaskId.taskId : 'task');
    const url = window.URL.createObjectURL(new Blob([output], { type: 'text/plain;charset=utf-8' }));
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    window.URL.revokeObjectURL(url);
    setStatus(message('Output saved: {filename}', { filename }));
  }

  async function viewTaskLog(task) {
    if (!token) return;
    const rawId = task?.task_id || task?.TaskID || '';
    setLogLoading(rawId);
    if (!String(rawId).trim()) { setLogLoading(null); return; }
    const validatedTaskId = validateTaskId(rawId);
    if (!validatedTaskId.ok) {
      setTaskLog(message(validatedTaskId.message));
      setLogLoading(null);
      return;
    }
    const id = validatedTaskId.taskId;

    try {
      const { ok, data } = await api('GET', `/api/tasks/${encodeURIComponent(id)}/log`);
      const failureMessage = taskResponseError(data, 'Log unavailable', ok);
      if (failureMessage) {
        throw failureMessage;
      }
      setTaskLog(data.log ? { raw: data.log } : message('(No output yet)'));
    } catch (err) {
      setTaskLog(message('{operation} failed: {detail}', { operation: message('Log'), detail: errorMessage(err, 'Log unavailable') }));
    } finally {
      setLogLoading(null);
    }
    setSelectedTask(id);
  }

  async function viewTaskResult(task) {
    if (!token) return;
    const rawId = task?.task_id || task?.TaskID || '';
    setResultLoading(rawId);
    if (!String(rawId).trim()) { setResultLoading(null); return; }
    const validatedTaskId = validateTaskId(rawId);
    if (!validatedTaskId.ok) {
      setTaskResult(message(validatedTaskId.message));
      setResultLoading(null);
      return;
    }
    const id = validatedTaskId.taskId;

    try {
      const { ok, data } = await api('GET', `/api/tasks/${encodeURIComponent(id)}/result`);
      if (ok && isManagedGpuResult(data)) {
        // GPU-v1 results are Nodepool-validated typed JSON, never torrents or
        // managed log guidance. Render the envelope for both success and failure.
        setTaskResult({ raw: JSON.stringify(data.managed_gpu_result, null, 2) });
        setSelectedTask(id);
        return;
      }
      // Managed tasks deliberately persist output as a task log instead of a
      // legacy result torrent; the endpoint reports that with success=false
      // plus guidance. Surface the log inline rather than showing the
      // contract message as an error.
      if (ok && isManagedLogGuidanceResult(data)) {
        const { ok: logOk, data: logData } = await api(
          'GET',
          `/api/tasks/${encodeURIComponent(id)}/log`
        );
        const logFailure = taskResponseError(
          logData,
          'Managed output unavailable',
          logOk
        );
        if (logFailure) {
          throw logFailure;
        }
        const output = String(logData?.log ?? '');
        setTaskResult(
          message('{output}\n\n— Managed task: output is served from the task log above.', { output: output ? { raw: output } : message('(No managed output yet)') })
        );
        setSelectedTask(id);
        return;
      }
      const failureMessage = taskResponseError(data, 'Result unavailable', ok);
      if (failureMessage) {
        throw failureMessage;
      }
      setTaskResult({ raw: JSON.stringify(data, null, 2) });
    } catch (err) {
      setTaskResult(message('{operation} failed: {detail}', { operation: message('Result'), detail: errorMessage(err, 'Result unavailable') }));
    } finally {
      setResultLoading(null);
    }
    setSelectedTask(id);
  }

  async function cancelTask(task) {
    if (!token) return;
    const rawId = task?.task_id || task?.TaskID || '';
    if (!String(rawId).trim()) return;
    setCancelLoading(rawId);
    const validatedTaskId = validateTaskId(rawId);
    if (!validatedTaskId.ok) {
      setStatus(failureStatus(validatedTaskId.message));
      setCancelLoading(null);
      return;
    }
    const id = validatedTaskId.taskId;

    try {
      const { ok, data } = await api('POST', `/api/tasks/${encodeURIComponent(id)}/stop`);
      const failureMessage = taskResponseError(data, 'The Master did not accept the stop request.', ok);
      if (failureMessage) {
        throw failureMessage;
      }
      await refreshTasks();
      setLastRefresh(Date.now());
      setStatus(message('Task cancelled: {id}', { id }));
    } catch (err) {
      setStatus(failureStatus('Cancel failed: {detail}', { detail: errorMessage(err) }));
    } finally {
      setCancelLoading(null);
    }
  }

  function requestTaskCancellation(task) {
    if (!token) return;
    const rawId = task?.task_id || task?.TaskID || '';
    if (!String(rawId).trim()) return;
    setPendingCancel({ id: String(rawId), task });
  }

  async function confirmTaskCancellation() {
    const pending = pendingCancel;
    if (!pending || !token || cancelConfirmationInFlight.current) return;
    cancelConfirmationInFlight.current = true;
    setPendingCancel(null);
    try {
      await cancelTask(pending.task);
    } finally {
      cancelConfirmationInFlight.current = false;
    }
  }

  async function downloadArtifact(task) {
    if (!token) return;
    const rawId = task?.task_id || task?.TaskID || selectedTask || '';
    if (!String(rawId).trim()) return;
    setDownloadLoading(rawId);
    const validatedTaskId = validateTaskId(rawId);
    if (!validatedTaskId.ok) {
      setStatus(failureStatus(validatedTaskId.message));
      setDownloadLoading(null);
      return;
    }
    const id = validatedTaskId.taskId;

    const request = createRequestTimeout(undefined, ARTIFACT_REQUEST_TIMEOUT_MS);
    try {
      const res = await fetch(`${apiBase}/api/tasks/${encodeURIComponent(id)}/artifact/download`, {
        headers: { Authorization: `Bearer ${token}` },
        signal: request.signal,
      });

      if (!res.ok) {
        const data = await readJson(res);
        const serverMessage = data.message || data.status_message;
        throw serverMessage
          ? new Error(serverMessage)
          : localeError(res.status >= 500
            ? 'Server error ({status}). Please try again later.'
            : 'The request failed (HTTP {status}).', { status: res.status });
      }

      const blob = await res.blob();
      const disposition = res.headers.get('content-disposition') || '';
      const filename = artifactFilenameFromContentDisposition(disposition, id);
      const url = window.URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = filename;
      document.body.appendChild(a);
      a.click();
      a.remove();
      window.URL.revokeObjectURL(url);
      setStatus(message('Artifact downloaded: {filename}', { filename }));
    } catch (err) {
      const detail = request.didTimeout() ? message('The download timed out. Please try again.') : errorMessage(err);
      setStatus(failureStatus('Download failed: {detail}', { detail }));
    } finally {
      request.dispose();
      setDownloadLoading(null);
    }
  }

  function signOut() {
    // Nodepool ends the session too, so a copy of the token stops working. This page signs out either way.
    void fetch(`${apiBase}/api/logout`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${tokenRef.current || token}` },
      keepalive: true,
    }).catch(() => {});
    logout();
  }

  // `notice` says why the session ended; a button click passes no notice.
  function logout(notice = 'Please log in to manage tasks') {
    clearStoredSession(window.sessionStorage, SESSION_KEY);
    setupController.current?.cancel();
    vpnReadyToken.current = '';
    tokenRef.current = '';
    balanceRefresh.current?.clear();
    setToken('');
    setBalance(null);
    setBalanceError('');
    setTasks([]);
    setLoadedTasksToken('');
    setTasksLoadError('');
    setSetupPhase('');
    setSetupErrorPhase('');
    setSelectedTask('');
    setTaskLog('');
    setTaskResult('');
    setPendingCancel(null);
    setStatus(notice);
    setTaskSource('');
    setTaskInput('');
    setSourceError(null);
    setTemplateId('');
    setDryRun(null);
    setLastRefresh(null);
  }

  function isTerminalStatus(statusText) {
    const normalized = String(statusText || '').toUpperCase();
    return normalized === 'COMPLETED' || normalized === 'FAILED' || normalized === 'CANCELLED';
  }

  const taskSnapshotReady = !!token && loadedTasksToken === token;
  // An answer is shown only for the exact source, input, and resources it was made for.
  const dryRunView = dryRun && dryRun.signature === dryRunSignature(program, taskInput, resourceValues)
    ? dryRun.view
    : null;
  // Send task waits for a quote for this exact task, and for a cap that covers it.
  const sendBlock = sendBlockReason({ view: dryRunView, maxCpt });
  const taskSummary = taskSnapshotReady
    ? tasks.reduce((summary, task) => {
        const status = String(task.status || task.Status || '').toUpperCase();
        if (!isTerminalStatus(status)) summary.open += 1;
        if (status === 'COMPLETED') summary.completed += 1;
        return summary;
      }, { open: 0, completed: 0 })
    : null;

  const taskListView = getTaskListView({
    tasks,
    initialLoading: !!token && loadedTasksToken !== token && !tasksLoadError,
    error: tasksLoadError,
  });

  const startupBusy = startupStatus.state === 'checking' || (startupStatus.state === 'ready' && !sessionReady);
  const phaseLabels = {
    starting: 'Preparing the console',
    connecting: 'Preparing network services',
    resources: 'Loading runtime resources',
    services: 'Starting services',
    ready: 'Preparing your session',
  };
  const startupLabel = startupStatus.state === 'failed'
    ? message('Hivemind could not start{code}. Close and reopen the application.', { code: startupStatus.code ? ` (${startupStatus.code})` : '' })
    : startupStatus.state === 'error'
      ? startupStatus.message
      : !sessionReady && startupStatus.state === 'ready'
        ? phaseLabels.ready
        : phaseLabels[startupStatus.phase] || phaseLabels.starting;

  if (startupStatus.state !== 'ready' || !sessionReady) {
    return (
      <main className="startup-screen">
        <Card className="startup-card" aria-busy={startupBusy}>
          <CardContent className="startup-content">
            <span className="startup-icon" aria-hidden="true"><Workflow /></span>
            <p className="eyebrow">Hivemind</p>
            <h1>{t("Master console")}</h1>
            <LocaleSelect />
            <p className="startup-message" role="status" aria-live="polite">{t(startupLabel)}</p>
            {startupBusy ? <Skeleton className="h-2 w-20" aria-hidden="true" /> : null}
            {startupStatus.state === 'error' ? (
              <Button type="button" onClick={() => void startupController.current.start()}>{t("Check again")}</Button>
            ) : null}
          </CardContent>
        </Card>
      </main>
    );
  }

  const isStatusError = status?.tone === 'error';
  const showStatus = !!token || loginLoading || isStatusError;
  const taskCountsCaption = tasksLoadError
    ? 'Last loaded snapshot'
    : taskSnapshotReady
      ? 'From the latest task list'
      : 'Loading task list';

  return (
    <main className="app-shell">
      <div className="app-container">
        <header className="app-header">
          <div className="brand-lockup">
            <span className="brand-mark" aria-hidden="true"><Workflow /></span>
            <div>
              <p className="eyebrow">Hivemind</p>
              <h1>{t("Master console")}</h1>
            </div>
          </div>
          <div className="header-actions">
            <LocaleSelect />
            <Button
              type="button"
              variant="outline"
              size="icon"
              aria-label={t(theme === 'dark' ? 'Switch to light theme' : 'Switch to dark theme')}
              title={t(theme === 'dark' ? 'Switch to light theme' : 'Switch to dark theme')}
              onClick={() => setTheme((current) => current === 'dark' ? 'light' : 'dark')}
            >
              {theme === 'dark' ? <Sun aria-hidden="true" /> : <Moon aria-hidden="true" />}
            </Button>
            {token ? (
              <Button type="button" variant="outline" onClick={() => signOut()}>
                <LogOut aria-hidden="true" />{t("Sign out")}</Button>
            ) : null}
          </div>
        </header>

        {!token ? (
          <Card className="login-card">
            <CardHeader className="compact-card-header">
              <CardTitle className="section-title" role="heading" aria-level="2">{t("Sign in")}</CardTitle>
              <CardDescription>{t("Connect your Master console to your Hivemind account.")}</CardDescription>
            </CardHeader>
            <CardContent>
              <div className="login-form">
                <p className="login-note">{t("Your password is entered on the Hivemind website, not in this console. Authorize this console there to continue.")}</p>
                <Button type="button" className="login-submit" onClick={handleSignIn} disabled={loginLoading}>
                  {loginLoading ? <RefreshCw className="animate-spin" aria-hidden="true" /> : null}
                  {loginLoading ? t("Waiting for website authorization…") : t("Sign in with the Hivemind website")}
                </Button>
                {loginLoading ? (
                  <Button type="button" variant="outline" onClick={cancelSignIn}>{t("Cancel")}</Button>
                ) : null}
                {signInUrl ? (
                  <p className="login-note">
                    {t("If no window opened,")} <a href={signInUrl} target="_blank" rel="noopener noreferrer">{t("open the sign-in page")}</a>
                  </p>
                ) : null}
              </div>
            </CardContent>
          </Card>
        ) : (
          <>
            <Card className="account-strip">
              <CardContent className="account-strip-content">
                <div className="account-identity">
                  <span className="account-indicator" aria-hidden="true" />
                  <div>
                    <span className="account-label">{t("Signed in")}</span>
                    <strong>{username}</strong>
                  </div>
                </div>
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => void retryTaskRefresh()}
                  disabled={setupPhase !== '' || loadedTasksToken !== token}
                >
                  <RefreshCw aria-hidden="true" />{t("Refresh tasks")}</Button>
              </CardContent>
            </Card>

            <section className="summary-grid" aria-label={t("Account and task overview")}>
              <SummaryCard
                icon={CircleDollarSign}
                label={t("CPT balance")}
                value={balance === null
                  ? balanceError ? t("Unavailable") : <Skeleton className="h-7 w-28" aria-label={t("Loading balance")} />
                  : `${balance.toFixed(2)} CPT`}
                caption={balanceError
                  ? balance === null ? t("Could not load account balance") : t("Showing last received value")
                  : t("Current account balance")}
              />
              <SummaryCard
                icon={Activity}
                label={t("Open tasks")}
                value={taskSummary ? taskSummary.open : '—'}
                caption={t(taskCountsCaption)}
              />
              <SummaryCard
                icon={CheckCircle2}
                label={t("Completed tasks")}
                value={taskSummary ? taskSummary.completed : '—'}
                caption={t(taskCountsCaption)}
              />
            </section>

            {balanceError && balance !== null ? (
              <p className="balance-note" role="note">{t("Could not refresh the balance; showing the last received value.")}</p>
            ) : null}
          </>
        )}

        {showStatus ? (
          <div
            className={cn('status-banner', isStatusError && 'status-banner-error')}
            role={isStatusError ? 'alert' : 'status'}
            aria-live="polite"
          >
            <span>{t(status)}</span>
            {token && setupErrorPhase === 'connecting' ? (
              <Button type="button" variant="outline" size="sm" onClick={retrySetup}>{t("Retry connection")}</Button>
            ) : null}
          </div>
        ) : null}

        {token ? (
          <Tabs value={activeTab} onValueChange={setActiveTab} className="workspace-tabs">
            <TabsList className="workspace-tabs-list" aria-label={t("Master workspace")}>
              <TabsTrigger value="tasks"><FileText aria-hidden="true" />{t("Tasks")}</TabsTrigger>
              <TabsTrigger value="submit"><Send aria-hidden="true" />{t("Submit")}</TabsTrigger>
              <TabsTrigger value="jobs"><Layers aria-hidden="true" />{t("Jobs")}</TabsTrigger>
              <TabsTrigger value="llm"><MessageSquare aria-hidden="true" />{t("LLM Chat")}</TabsTrigger>
              <TabsTrigger value="pipelines"><Workflow aria-hidden="true" />{t("Pipelines")}</TabsTrigger>
              <TabsTrigger value="tokens"><KeyRound aria-hidden="true" />{t("API tokens")}</TabsTrigger>
            </TabsList>

            <TabsContent value="tasks" className="workspace-panel animate-in fade-in-0 slide-in-from-bottom-1 duration-200">
              <Card className="tasks-card" aria-busy={taskListView === 'loading'}>
                <CardHeader className="section-card-header">
                  <div>
                    <CardTitle className="section-title" role="heading" aria-level="2">{t("Your tasks")}</CardTitle>
                    <CardDescription>
                      {lastRefresh
                        ? t('Updated {seconds}s ago', { seconds: Math.max(0, Math.round((Date.now() - lastRefresh) / 1000)) })
                        : t("Task status, output, and settled usage")}
                    </CardDescription>
                  </div>
                  <Badge variant="outline">
                    {taskSnapshotReady ? t(tasks.length === 1 ? '{count} task' : '{count} tasks', { count: tasks.length }) : t("Task list")}
                  </Badge>
                </CardHeader>
                <CardContent className="task-content">
                  {taskListView === 'loading' ? (
                    <div className="task-skeleton" aria-label={t("Loading tasks")} role="status">
                      <Skeleton className="h-28 w-full" />
                      <Skeleton className="h-28 w-full" />
                    </div>
                  ) : taskListView === 'error' ? (
                    <div className="empty-state" role="alert">
                      <p>{tasksLoadError ? t(tasksLoadError) : t("Tasks could not be loaded.")}</p>
                      {setupErrorPhase === 'connecting' ? null : (
                        <Button type="button" variant="outline" onClick={() => void retryTaskRefresh()} disabled={setupPhase !== ''}>
                          <RefreshCw aria-hidden="true" />{t("Retry task loading")}</Button>
                      )}
                    </div>
                  ) : taskListView === 'empty' ? (
                    <div className="empty-state">
                      <span className="empty-state-icon" aria-hidden="true"><FileText /></span>
                      <p>{t("No tasks yet.")}</p>
                      <Button type="button" variant="outline" onClick={() => setActiveTab('submit')}>
                        <Send aria-hidden="true" />{t("Submit a task")}</Button>
                    </div>
                  ) : (
                    <>
                      {tasksLoadError ? (
                        <div className="task-refresh-note" role="note">
                          <span>{t(tasksLoadError)}{' '}{t("Showing the last received task list.")}</span>
                          <Button type="button" variant="outline" size="sm" onClick={() => void retryTaskRefresh()} disabled={setupPhase !== ''}>{t("Retry")}</Button>
                        </div>
                      ) : null}
                      <ul className="task-list">
                        {tasks.map((task, index) => {
                          const id = task.task_id || task.TaskID || '';
                          const statusText = String(task.status || task.Status || '').trim();
                          const normalizedStatus = statusText.toUpperCase();
                          const message = task.status_message || task.StatusMessage || '';
                          const waitingMessage = waitingForWorkersMessage(message);
                          const runtime = String(task.runtime || task.runtime_version || task.Runtime || '').trim();
                          const isManagedTask = runtime === 'managed-function-v0' || runtime === 'hcode';
                          const wallTimeValue = task.wall_time_ms ?? task.WallTimeMs;
                          const wallTimeMs = Number(wallTimeValue);
                          const hasWallTime = wallTimeValue !== null && wallTimeValue !== undefined && wallTimeValue !== '' && Number.isFinite(wallTimeMs);
                          const observability = normalizeTaskObservability(task);
                          const historicalOverCap = observability.historicalOverCap;
                          const terminal = isTerminalStatus(statusText);
                          const statusVariant = normalizedStatus === 'FAILED' || normalizedStatus === 'CANCELLED'
                            ? 'destructive'
                            : terminal ? 'outline' : 'secondary';
                          const isLogLoading = logLoading === id;
                          const isResultLoading = resultLoading === id;
                          const isCancelLoading = cancelLoading === id;
                          const isDownloadLoading = downloadLoading === id;
                          const outputView = isManagedTask ? taskOutputView(task) : null;

                          return (
                            <li key={id || `task-${index}`}>
                              <Card className="task-row">
                                <CardContent className="task-row-content">
                                  <div className="task-row-heading">
                                    <strong className="task-id">{id || t("Task ID unavailable")}</strong>
                                    <Badge variant={statusVariant}>{t(statusText || 'Unknown status')}</Badge>
                                  </div>
                                  {message ? <p className="task-message">{waitingMessage ? t(waitingMessage) : message}</p> : null}
                                  {outputView ? (
                                    <div className="task-output-block">
                                      <div className="task-output-heading">
                                        <strong>{t("Output")}</strong>
                                        <span className="task-output-tools">
                                          <Button type="button" variant="outline" size="sm" onClick={() => void copyTaskOutput(task)}>
                                            <Copy aria-hidden="true" />{t("Copy output")}
                                          </Button>
                                          <Button type="button" variant="outline" size="sm" onClick={() => saveTaskOutput(task)}>
                                            <Download aria-hidden="true" />{t("Save output")}
                                          </Button>
                                        </span>
                                      </div>
                                      <pre>{outputView.text}</pre>
                                      {outputView.truncated ? (
                                        <p className="task-note">{t('Showing the first {shown} of {total} characters. Save output keeps all of it.', { shown: OUTPUT_PREVIEW_CHARS, total: outputView.totalChars })}</p>
                                      ) : null}
                                    </div>
                                  ) : null}
                                  <div className="task-meta">
                                    <span>{t('Wall {time}', { time: hasWallTime ? `${(wallTimeMs / 1000).toFixed(1)}s` : '—' })}</span>
                                    <span>{observability.billingSettled
                                      ? observability.billedAmount === null
                                        ? t("Charge settled; amount unknown")
                                        : t('Charged {amount} CPT{note}', { amount: observability.billedAmount, note: t(historicalOverCap ? ' (above recorded max_cpt; fee included)' : ' (fee included)') })
                                      : t("Charge pending")}</span>
                                    {observability.retryCount === null
                                      ? <span>{t("Retry counter unavailable")}</span>
                                      : observability.retryCount > 0
                                        ? <span>{t('Retry counter {count}', { count: observability.retryCount })}</span>
                                        : null}
                                  </div>
                                  <Separator className="task-separator" />
                                  <dl className="observability-grid">
                                    <dt>{t("Computer")}</dt>
                                    <dd>{observability.workerId || t("Not selected yet")}</dd>
                                    <dt>{t("Shared by")}</dt>
                                    <dd>{observability.providerUser || t("Not available yet")}</dd>
                                    <dt>{t("Progress")}</dt>
                                    <dd>{t(observability.dispatchStatus)}</dd>
                                    <dt>{t("Aggregate replica usage")}</dt>
                                    <dd>{observability.usageUnits === null ? t("Unknown") : t('{usage} CPT before fee', { usage: observability.usageUnits })}</dd>
                                    <dt>{runtime === 'hcode' ? t("Submitted max_cpt") : t("Task charge cap")}</dt>
                                    <dd>{observability.chargeCapCpt === null ? '—' : observability.chargeCapCpt} CPT{runtime === 'hcode' ? t(" (hcode: task-wide, fee included)") : t(", fee included")}</dd>
                                    <dt>{t("Settled charge-cap remainder")}</dt>
                                    <dd>
                                      {observability.settledRemainderCpt === null
                                        ? observability.billingSettled ? t("Unknown") : t("Available after settlement")
                                        : `${observability.settledRemainderCpt} CPT`}
                                    </dd>
                                  </dl>
                                  {historicalOverCap ? (
                                    <p className="task-note" role="note">{t("This charge exceeds the recorded max_cpt. Earlier v1 billing used max_cpt per replica, but this view does not show the billing version; review the task ledger before attributing the difference. Today’s task-wide cap is not retroactive.")}</p>
                                  ) : null}
                                  <div className="task-actions">
                                    <Button type="button" variant="outline" size="sm" onClick={() => void viewTaskLog(task)} disabled={isLogLoading}>
                                      <FileText aria-hidden="true" />{isLogLoading ? t("Loading…") : t("Log")}
                                    </Button>
                                    {isManagedTask ? (
                                      outputView ? null : <span className="task-output-note">{t("Output in Log")}</span>
                                    ) : (
                                      <Button type="button" variant="outline" size="sm" onClick={() => void viewTaskResult(task)} disabled={isResultLoading}>
                                        {isResultLoading ? t("Loading…") : t("Result")}
                                      </Button>
                                    )}
                                    <Button type="button" variant="outline" size="sm" onClick={() => void downloadArtifact(task)} disabled={isDownloadLoading}>
                                      <Download aria-hidden="true" />{isDownloadLoading ? t("Downloading…") : t("Download")}
                                    </Button>
                                    <Button type="button" variant="destructive" size="sm" onClick={() => requestTaskCancellation(task)} disabled={isCancelLoading || terminal}>
                                      {isCancelLoading ? t("Cancelling…") : t("Cancel")}
                                    </Button>
                                  </div>
                                </CardContent>
                              </Card>
                            </li>
                          );
                        })}
                      </ul>
                    </>
                  )}
                </CardContent>
              </Card>

              <Card className="detail-card">
                <CardHeader className="section-card-header">
                  <div>
                    <CardTitle className="section-title" role="heading" aria-level="2">{t("Task detail")}</CardTitle>
                    <CardDescription>{selectedTask || t("Select a task to inspect its output")}</CardDescription>
                  </div>
                </CardHeader>
                <CardContent className="detail-grid">
                  <SavedOutputs taskId={selectedTask} api={panelApi} token={token} />
                  <section className="detail-pane" aria-label={t("Task log")}>
                    <h3><FileText aria-hidden="true" />{t("Log")}</h3>
                    <pre>{logLoading ? t("Loading log…") : t(taskLog || '(No output yet)')}</pre>
                  </section>
                  <section className="detail-pane" aria-label={t("Task result")}>
                    <h3><Activity aria-hidden="true" />{t("Result")}</h3>
                    <pre>{resultLoading ? t("Loading result…") : t(taskResult || '(No result yet)')}</pre>
                  </section>
                </CardContent>
              </Card>
            </TabsContent>

            <TabsContent value="submit" className="workspace-panel animate-in fade-in-0 slide-in-from-bottom-1 duration-200">
              <Card className="submit-card">
                <CardHeader className="section-card-header">
                  <div>
                    <CardTitle className="section-title" role="heading" aria-level="2">{t("Submit a task")}</CardTitle>
                    <CardDescription>{t("hcode runs as a deterministic, replicated task.")}</CardDescription>
                  </div>
                </CardHeader>
                <CardContent>
                  <form className="submit-form" onSubmit={(event) => { event.preventDefault(); void submitTask(); }}>
                    <div className="field-stack">
                      <Label htmlFor="task-template">{t("Start from a template")}</Label>
                      <select
                        id="task-template"
                        className="template-select"
                        value={templateId}
                        onChange={(event) => applyTemplate(event.target.value)}
                      >
                        <option value="">{t("Choose a template…")}</option>
                        {SUBMIT_TEMPLATES.map((template) => (
                          <option key={template.id} value={template.id}>{t(template.label)}</option>
                        ))}
                      </select>
                      {templateId ? (
                        <p className="form-note">{t(SUBMIT_TEMPLATES.find((entry) => entry.id === templateId)?.summary ?? '')}</p>
                      ) : null}
                    </div>
                    <div className="field-stack">
                      <Label htmlFor="task-id">{t("Task ID")}</Label>
                      <Input
                        id="task-id"
                        value={taskId}
                        onChange={(event) => setTaskId(event.target.value)}
                        placeholder={t("Leave blank to assign an ID")}
                      />
                    </div>
                    <div className="field-stack">
                      <Label htmlFor="task-source">{wasmProgram ? t("Program") : t("Function source (hcode)")}</Label>
                      {wasmProgram ? (
                        <div className="program-file">
                          <span>{wasmProgram.name}</span>
                          <Button type="button" variant="outline" size="sm" onClick={() => setWasmProgram(null)}>{t("Remove")}</Button>
                        </div>
                      ) : (
                        <Textarea
                          id="task-source"
                          value={taskSource}
                          onChange={(event) => {
                            setTaskSource(event.target.value);
                            setSourceError(event.target.value.trim() ? null : 'Function source is required');
                          }}
                          placeholder={t("Write an hcode function. It reads its data through the input variable.")}
                          spellCheck={false}
                          rows={8}
                          aria-invalid={!!sourceError}
                          aria-describedby={sourceError ? 'task-source-error' : undefined}
                          className={cn(sourceError && 'border-destructive focus-visible:ring-destructive')}
                        />
                      )}
                      {wasmProgram ? null : (
                        <div className="program-file">
                          <Label htmlFor="task-program">{t("Or run a compiled program (.wasm)")}</Label>
                          <input
                            id="task-program"
                            type="file"
                            accept=".wasm,application/wasm"
                            onChange={(event) => { void chooseProgram(event.target.files?.[0]); event.target.value = ''; }}
                          />
                        </div>
                      )}
                      <p className="form-note">{t("A compiled program reads the input data from standard input and prints its result. Build it for wasm32-wasip1. It has no files and no network.")}</p>
                      {sourceError ? <p id="task-source-error" className="field-error" role="alert">{t(sourceError)}</p> : null}
                    </div>
                    <div className="field-stack">
                      <Label htmlFor="task-input">{t("Input data (JSON)")}</Label>
                      <Textarea
                        id="task-input"
                        value={taskInput}
                        onChange={(event) => setTaskInput(event.target.value)}
                        placeholder={t("Required, e.g. {\"n\": 42}")}
                        rows={5}
                        spellCheck={false}
                      />
                    </div>

                    <section className="dry-run-panel" aria-label={t("Dry run on this machine")}>
                      <div className="dry-run-heading">
                        <div>
                          <h3>{t("Dry run on this machine")}</h3>
                          <p>{t("Runs the function once here with the limits a replica uses and prices the task from its usage. It is an estimate: the network settles on what the Workers report.")}</p>
                        </div>
                        <Button
                          type="button"
                          variant="outline"
                          onClick={() => void runDryRun()}
                          disabled={dryRunLoading || loadedTasksToken !== token || !program.trim() || !taskInput.trim()}
                        >
                          <Play aria-hidden="true" />{dryRunLoading ? t("Running…") : t("Check and price")}
                        </Button>
                      </div>
                      {dryRunView ? (
                        <DryRunResult view={dryRunView} maxCpt={maxCpt} balance={balance} onUseCap={setMaxCpt} />
                      ) : null}
                    </section>
                    <div className="field-stack cap-field">
                      <Label htmlFor="max-cpt">{t("Task charge cap (CPT, fee included)")}</Label>
                      <Input id="max-cpt" type="number" min="0" value={maxCpt} onChange={(event) => setMaxCpt(event.target.value)} />
                    </div>
                    <details className="advanced-fields">
                      <summary>{t("Advanced: computer requirements")}</summary>
                      <div className="resource-fields">
                        <div className="field-stack">
                          <Label htmlFor="cpu-score">{t("CPU score")}</Label>
                          <Input id="cpu-score" type="number" min="0" value={cpuScore} onChange={(event) => setCpuScore(event.target.value)} />
                        </div>
                        <div className="field-stack">
                          <Label htmlFor="gpu-score">{t("GPU score")}</Label>
                          <Input id="gpu-score" type="number" min="0" value={gpuScore} onChange={(event) => setGpuScore(event.target.value)} />
                        </div>
                        <div className="field-stack">
                          <Label htmlFor="memory-gb">{t("Memory GB")}</Label>
                          <Input id="memory-gb" type="number" min="0" value={memoryGb} onChange={(event) => setMemoryGb(event.target.value)} />
                        </div>
                        <div className="field-stack">
                          <Label htmlFor="gpu-memory-gb">{t("GPU memory GB")}</Label>
                          <Input id="gpu-memory-gb" type="number" min="0" value={gpuMemoryGb} onChange={(event) => setGpuMemoryGb(event.target.value)} />
                        </div>
                        <div className="field-stack">
                          <Label htmlFor="storage-gb">{t("Storage GB")}</Label>
                          <Input id="storage-gb" type="number" min="0" value={storageGb} onChange={(event) => setStorageGb(event.target.value)} />
                        </div>
                        <div className="field-stack">
                          <Label htmlFor="host-count">{t("Host count")}</Label>
                          <Input id="host-count" type="number" min="1" value={hostCount} onChange={(event) => setHostCount(event.target.value)} />
                        </div>
                      </div>
                    </details>
                    <p className="form-note">{t("Three Worker replicas share this task-wide cap through a deterministic split. It includes the platform fee; automatic paid retries are disabled until a funded platform treasury is available, so retry work is not charged to you.")}</p>
                    {sendBlock && program.trim() && taskInput.trim() ? (
                      <p className="form-note" role="status">{t(sendBlock)}</p>
                    ) : null}
                    <div className="submit-actions">
                      <Button type="submit" disabled={submitLoading || loadedTasksToken !== token || !program.trim() || !!sourceError || !!sendBlock}>
                        <Send aria-hidden="true" />{submitLoading ? t("Sending…") : t("Send task")}
                      </Button>
                    </div>
                  </form>
                </CardContent>
              </Card>
            </TabsContent>

            <TabsContent value="jobs" className="workspace-panel">
              <JobsPanel token={token} api={panelApi} active={activeTab === 'jobs'} />
            </TabsContent>

            <TabsContent value="tokens" className="workspace-panel">
              <TokensPanel token={token} api={panelApi} active={activeTab === 'tokens'} />
            </TabsContent>

            {/* Stays mounted while another tab is open, so a conversation survives switching tabs. */}
            <TabsContent value="llm" forceMount hidden={activeTab !== 'llm'} className="workspace-panel animate-in fade-in-0 slide-in-from-bottom-1 duration-200">
              <LlmChatPanel token={token} apiBase={apiBase} />
            </TabsContent>

            <TabsContent value="pipelines" className="workspace-panel animate-in fade-in-0 slide-in-from-bottom-1 duration-200">
              <PipelineRunCard token={token} api={panelApi} />
            </TabsContent>
          </Tabs>
        ) : null}

        <AlertDialog
          open={!!pendingCancel}
          onOpenChange={(open) => { if (!open) setPendingCancel(null); }}
        >
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>{t("Cancel this task?")}</AlertDialogTitle>
              <AlertDialogDescription>{t("A stop request will be sent for")}{' '}<strong className="dialog-task-id">{pendingCancel?.id}</strong>{t(". This cannot be undone.")}</AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel>{t("Keep task")}</AlertDialogCancel>
              <AlertDialogAction onClick={() => void confirmTaskCancellation()}>{t("Cancel task")}</AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      </div>
    </main>
  );
}
