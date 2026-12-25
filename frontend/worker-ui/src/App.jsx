import { useEffect, useRef, useState } from 'react';
import { LogOut, Moon, Sun, UserRound } from 'lucide-react';
import './console.css';
import { LocaleSelect, useLocale } from './LocaleProvider.jsx';
import { errorMessage, localeError, message } from './locale.mjs';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent } from '@/components/ui/card';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';
import { WorkerBenchmark } from './components/worker-benchmark.jsx';
import { WorkerSharing } from './components/worker-sharing.jsx';
import { WorkerResources } from './components/worker-resources.jsx';
import { WorkerComputer } from './components/worker-computer.jsx';
import { WorkerDashboard } from './components/worker-dashboard.jsx';
import { LoadingPanel } from './components/worker-setup-panels.jsx';
import { clearStoredSession, isExpiredJwt, readStoredSession, saveStoredSession } from './authSession.mjs';
import { readThemePreference, writeThemePreference } from './themePreference.mjs';
import {
  buildBenchmarkRerunRequest,
  buildBenchmarkStatusRequest,
  normalizeBenchmark,
} from './workerBenchmark.mjs';
import {
  buildRegisterWorkerBody,
  buildRegisterWorkerRequest,
  emptyProfile,
  normalizeWorkerProfile,
  registrationOwnerUsername,
} from './workerProfile.mjs';
import {
  buildWorkerDashboardRequest,
  createNonOverlappingPoll,
  normalizeWorkerDashboard,
} from './workerDashboard.mjs';
import {
  createSetupAttemptController,
  createWorkerStartupStatusReader,
  fetchWithDeadline,
  getWorkerSetupErrorMessage,
  parseWebAuthorizationStart,
  pollWebAuthorization,
  WorkerFetchTimeoutError,
  WorkerLoginError,
  isCurrentSessionAttempt,
  waitForWorkerStartup,
} from './workerStartup.mjs';

const IP_PATTERN = /^[\w.-]+:\d{1,5}$/;
const SESSION_KEY = 'hivemind.worker.session.v1';

function validateWorkerEndpoint(value) {
  const endpoint = String(value || '').trim();
  if (!endpoint) return null; // blank = session-only registration
  if (!IP_PATTERN.test(endpoint)) return 'Invalid format. Expected host:port (e.g. 127.0.0.1:50053)';
  return null;
}

// The Worker refuses a registration for another account until it restarts. This is the text it sends back.
const WORKER_BOUND_TO_OTHER_ACCOUNT = 'This Worker is already connected to another account. Restart the Worker before signing in with a different account.';

export default function WorkerApp() {
  const { t } = useLocale();
  const workerControlBase = String(import.meta.env.VITE_WORKER_CONTROL_BASE || 'http://127.0.0.1:18080')
    .trim()
    .replace(/\/+$/, '');
  const [initialSession] = useState(() => readStoredSession(window.sessionStorage, SESSION_KEY));
  const [theme, setTheme] = useState(() => readThemePreference());

  useEffect(() => {
    document.documentElement.classList.toggle('dark', theme === 'dark');
    writeThemePreference(theme);
  }, [theme]);

  const [username, setUsername] = useState(initialSession.username);
  const [token, setToken] = useState(initialSession.token);
  const [authenticatedUsername, setAuthenticatedUsername] = useState(initialSession.username);
  const [status, setStatus] = useState(initialSession.token ? 'Session restored' : '');
  const [loginLoading, setLoginLoading] = useState(false);
  const [profileLoading, setProfileLoading] = useState(false);
  const [profileError, setProfileError] = useState(null);
  const [refreshLoading, setRefreshLoading] = useState(false);
  const [workerIp, setWorkerIp] = useState('');
  const [profile, setProfile] = useState(emptyProfile);
  const [profileLoaded, setProfileLoaded] = useState(false);
  const [registration, setRegistration] = useState(null);
  const [dashboard, setDashboard] = useState(null);
  const [dashboardLoading, setDashboardLoading] = useState(false);
  const [dashboardError, setDashboardError] = useState('');
  const [benchmark, setBenchmark] = useState(null);
  const [benchmarkLoading, setBenchmarkLoading] = useState(false);
  const [benchmarkError, setBenchmarkError] = useState('');
  const [benchmarkRerunLoading, setBenchmarkRerunLoading] = useState(false);
  const [backendReady, setBackendReady] = useState(false);
  const [startupStatus, setStartupStatus] = useState({ state: 'initializing', phase: 'starting', code: null });
  const [startupError, setStartupError] = useState(null);
  const [startupRetryCount, setStartupRetryCount] = useState(0);
  const [setupActive, setSetupActive] = useState(false);
  const [setupPhase, setSetupPhase] = useState('starting');
  const [setupError, setSetupError] = useState('');
  const [setupErrorKind, setSetupErrorKind] = useState('');
  const [webAuthorizationUrl, setWebAuthorizationUrl] = useState('');
  const sessionTokenRef = useRef(initialSession.token);
  const dashboardRefreshRef = useRef(null);
  const setupControllerRef = useRef(null);
  if (!setupControllerRef.current) setupControllerRef.current = createSetupAttemptController();

  async function readJson(res) {
    const text = await res.text();
    if (!text) return {};
    try {
      return JSON.parse(text);
    } catch {
      return {};
    }
  }

  async function fetchJsonWithDeadline(url, options) {
    return fetchWithDeadline(fetch, url, options, {
      consumeResponse: async (response) => ({
        ok: response.ok,
        status: response.status,
        data: await readJson(response),
      }),
    });
  }

  // The authorization URL is only known after this request, so the browser
  // window is opened from runSetup rather than from the click handler.
  async function startWebAuthorization({ signal }) {
    let res;
    try {
      res = await fetchJsonWithDeadline(`${workerControlBase}/api/auth/start`, { method: 'POST', signal });
    } catch (error) {
      if (error instanceof WorkerFetchTimeoutError || error?.name === 'AbortError') throw error;
      throw new WorkerLoginError('authorization-start');
    }
    if (!res.ok) {
      // The Worker says so when it is not connected to the website, so the user is not sent to "open the Worker app".
      const disabled = res.data?.code === 'website_sign_in_disabled';
      throw new WorkerLoginError(disabled ? 'authorization-disabled' : 'authorization-start', res.status);
    }
    return { authorizeUrl: parseWebAuthorizationStart(res.data), statusKey: String(res.data.status_key || '') };
  }

  async function readWebAuthorizationStatus(statusKey, { signal }) {
    const res = await fetchWithDeadline(fetch, `${workerControlBase}/api/auth/status`, {
      method: 'GET',
      headers: { Authorization: `Bearer ${statusKey}` },
      cache: 'no-store',
      signal,
    }, {
      timeoutMs: 10_000,
      consumeResponse: async (response) => ({ ok: response.ok, text: await response.text() }),
    });
    // Any failure here is retried by pollWebAuthorization until its overall cap.
    if (!res.ok) throw new Error('Browser authorization status is unavailable.');
    try {
      return JSON.parse(res.text);
    } catch {
      throw new Error('Browser authorization status is unavailable.');
    }
  }

  async function refreshLocalProfile({ signal, isCurrent = () => true } = {}) {
    if (!isCurrent()) return null;
    const ipError = validateWorkerEndpoint(workerIp);
    if (ipError) throw localeError(ipError);

    let res;
    try {
      res = await fetchJsonWithDeadline(`${workerControlBase}/api/worker-info`, { signal });
    } catch (error) {
      if (!isCurrent()) return null;
      if (error instanceof WorkerFetchTimeoutError) throw error;
      throw localeError('This computer app could not be reached. Make sure it is open and try again.');
    }
    if (!isCurrent()) return null;
    const data = res.data;
    if (!res.ok || !data.success || !data.profile) {
      throw localeError('This computer app could not be reached. Make sure it is open and try again.');
    }

    const normalized = normalizeWorkerProfile(data.profile, workerIp);
    if (!isCurrent()) return null;
    setProfile(normalized);
    setProfileLoaded(true);
    // Keep a detected callback address editable but never mandatory; a blank
    // field registers this worker as session-only.
    if (!workerIp.trim() && normalized.ip) setWorkerIp(normalized.ip);
    return normalized;
  }

  async function bootstrapVpn(authToken, { signal, isCurrent = () => true } = {}) {
    if (!authToken) throw localeError('Login is required before VPN bootstrap');
    if (!isCurrent() || sessionTokenRef.current !== authToken) return null;

    let res;
    try {
      res = await fetchJsonWithDeadline(`${workerControlBase}/api/vpn/bootstrap`, {
        method: 'POST',
        headers: { Authorization: `Bearer ${authToken}` },
        signal,
      });
    } catch (error) {
      if (!isCurrent() || sessionTokenRef.current !== authToken) return null;
      if (error instanceof WorkerFetchTimeoutError) throw error;
      throw localeError('The network connection is not ready. Please try again.');
    }
    if (!isCurrent() || sessionTokenRef.current !== authToken) return null;
    const data = res.data;
    if (res.status === 401) {
      logout('Session expired. Please log in again.');
      throw localeError('Session expired. Please log in again.');
    }
    if (!res.ok || !data.success || !['ready', 'disabled'].includes(String(data.state || ''))) {
      throw localeError('The network connection is not ready. Please try again.');
    }
    setStatus(data.state === 'disabled' ? 'Connected in local mode' : 'Connected to Hivemind network');
    return data;
  }

  async function registerWorker(authToken, workerProfile, endpoint, { signal, isCurrent = () => true, accountOwner = '' } = {}) {
    // The caller passes the account of this attempt. The state values here belong to the render that
    // started the attempt, so right after a browser sign-in they are still empty.
    const ownerUsername = registrationOwnerUsername(accountOwner || authenticatedUsername, username);
    if (!authToken || !ownerUsername) throw localeError('Sign in before connecting this computer.');
    if (!isCurrent() || sessionTokenRef.current !== authToken) return null;
    // Avoid a request Nodepool must reject after this tab's JWT has expired.
    if (isExpiredJwt(authToken)) {
      logout('Session expired. Please log in again.');
      setRegistration({ success: false, message: 'Session expired. Please log in again.' });
      throw localeError('Session expired. Please log in again.');
    }
    setStatus('Preparing this computer...');

    try {
      // Blank until the profile has loaded. The Worker then registers under its machine identity, not the account name.
      const workerId = String(workerProfile.worker_id || '').trim();
      const request = buildRegisterWorkerRequest(
        workerControlBase,
        authToken,
        buildRegisterWorkerBody(ownerUsername, workerProfile, endpoint),
      );
      let res;
      try {
        res = await fetchJsonWithDeadline(request.url, { ...request.options, signal });
      } catch (error) {
        if (!isCurrent() || sessionTokenRef.current !== authToken) return null;
        if (error instanceof WorkerFetchTimeoutError) throw error;
        throw localeError('The network connection is not ready. Please try again.');
      }
      if (!isCurrent() || sessionTokenRef.current !== authToken) return null;
      const data = res.data;
      if (!res.ok) {
        if (res.status === 401) {
          logout('Session expired. Please log in again.');
          throw localeError('Session expired. Please log in again.');
        }
        if (res.status === 409) throw localeError(WORKER_BOUND_TO_OTHER_ACCOUNT);
        throw new Error(data.message || data.status_message || `HTTP ${res.status}`);
      }
      if (!data.success) throw localeError('This computer could not be connected. Please try again.');

      setRegistration({
        success: true,
        message: 'This computer is connected and ready to receive tasks.',
        workerId,
      });
      setStatus('This computer is ready to receive tasks.');
      return data;
    } catch (err) {
      if (isCurrent() && sessionTokenRef.current === authToken) {
        setRegistration({ success: false, message: 'This computer could not be connected. Please try again.' });
        setStatus('This computer could not be connected. Please try again.');
      }
      throw err;
    }
  }
  useEffect(() => {
    // While a sign-in or restore is still registering this computer, a dashboard request would ask Nodepool about the
    // identity this Worker held before, and be refused. The effect runs again once the setup has finished.
    if (!token || !backendReady || setupActive) {
      if (!token) setDashboard(null);
      setDashboardError('');
      setDashboardLoading(false);
      dashboardRefreshRef.current = null;
      return undefined;
    }

    let cancelled = false;
    const refreshDashboard = createNonOverlappingPoll(async () => {
      if (cancelled || sessionTokenRef.current !== token) return;
      setDashboardLoading(true);
      try {
        const request = buildWorkerDashboardRequest(workerControlBase, token);
        let res;
        try {
          res = await fetchJsonWithDeadline(request.url, request.options);
        } catch {
          throw localeError('The worker dashboard could not be reached.');
        }
        if (cancelled || sessionTokenRef.current !== token) return;
        const data = res.data;
        if (cancelled || sessionTokenRef.current !== token) return;
        if (res.status === 401) {
          if (!cancelled && sessionTokenRef.current === token) {
            logout();
            setStatus('Session expired. Please log in again.');
          }
          return;
        }
        if (!res.ok || !data.success) {
          throw data.message || data.status_message
            ? new Error(data.message || data.status_message)
            : localeError('Dashboard request failed ({status})', { status: res.status });
        }
        const nextDashboard = normalizeWorkerDashboard(data);
        if (!cancelled && sessionTokenRef.current === token) {
          setDashboard(nextDashboard);
          setDashboardError('');
        }
      } catch (err) {
        if (!cancelled && sessionTokenRef.current === token) {
          setDashboardError(errorMessage(err, 'The worker dashboard could not be refreshed.'));
        }
      } finally {
        if (!cancelled && sessionTokenRef.current === token) setDashboardLoading(false);
      }
    });
    dashboardRefreshRef.current = refreshDashboard;
    void refreshDashboard();
    const id = setInterval(() => { void refreshDashboard(); }, 15000);
    return () => {
      cancelled = true;
      clearInterval(id);
      if (dashboardRefreshRef.current === refreshDashboard) dashboardRefreshRef.current = null;
    };
  }, [token, workerControlBase, backendReady, setupActive]);

  // The benchmark is a slow, gated workload: poll it on the same cadence as the
  // dashboard while signed in so a running measurement shows live progress and
  // settles back to a cached report when it finishes.
  useEffect(() => {
    // Same as the dashboard: wait until a sign-in or restore has finished registering this computer.
    if (!token || !backendReady || setupActive) {
      if (!token) setBenchmark(null);
      setBenchmarkError('');
      setBenchmarkLoading(false);
      return undefined;
    }

    let cancelled = false;
    const refreshBenchmark = createNonOverlappingPoll(async () => {
      if (cancelled || sessionTokenRef.current !== token) return;
      setBenchmarkLoading(true);
      try {
        const request = buildBenchmarkStatusRequest(workerControlBase, token);
        let res;
        try {
          res = await fetchJsonWithDeadline(request.url, request.options);
        } catch {
          throw localeError('The benchmark could not be reached.');
        }
        if (cancelled || sessionTokenRef.current !== token) return;
        const data = res.data;
        if (res.status === 401) {
          if (!cancelled && sessionTokenRef.current === token) {
            logout();
            setStatus('Session expired. Please log in again.');
          }
          return;
        }
        if (!res.ok || !data.success) {
          throw data.message || data.status_message
            ? new Error(data.message || data.status_message)
            : localeError('Benchmark request failed ({status})', { status: res.status });
        }
        if (!cancelled && sessionTokenRef.current === token) {
          setBenchmark(normalizeBenchmark(data));
          setBenchmarkError('');
        }
      } catch (err) {
        if (!cancelled && sessionTokenRef.current === token) {
          setBenchmarkError(errorMessage(err, 'The benchmark could not be refreshed.'));
        }
      } finally {
        if (!cancelled && sessionTokenRef.current === token) setBenchmarkLoading(false);
      }
    });
    void refreshBenchmark();
    const id = setInterval(() => { void refreshBenchmark(); }, 15000);
    return () => {
      cancelled = true;
      clearInterval(id);
    };
  }, [token, workerControlBase, backendReady, setupActive]);

  async function handleBenchmarkRerun(component) {
    if (benchmarkRerunLoading || !token) return;
    setBenchmarkRerunLoading(true);
    try {
      const request = buildBenchmarkRerunRequest(workerControlBase, token, component);
      const res = await fetchJsonWithDeadline(request.url, request.options);
      if (res.status === 401) {
        logout('Session expired. Please log in again.');
        return;
      }
      const data = res.data;
      if (!res.ok || !data.success) {
        setBenchmarkError(data.message || data.status_message
          ? { raw: data.message || data.status_message }
          : message('The benchmark could not be started.'));
      } else {
        setBenchmarkError('');
      }
    } catch (err) {
      setBenchmarkError(errorMessage(err, 'The benchmark could not be started.'));
    } finally {
      setBenchmarkRerunLoading(false);
    }
    // Surface the queued/running state immediately rather than waiting for the
    // next poll tick.
    const status = buildBenchmarkStatusRequest(workerControlBase, token);
    fetchJsonWithDeadline(status.url, status.options)
      .then((result) => {
        if (result.ok && result.data.success && sessionTokenRef.current === token) {
          setBenchmark(normalizeBenchmark(result.data));
        }
      })
      .catch(() => {});
  }

  async function runSetup(options = {}) {
    const {
      kind = 'profile',
      authToken: suppliedToken = '',
      ownerUsername = '',
    } = options;
    const startingToken = suppliedToken || (kind === 'profile' || kind === 'login' ? '' : sessionTokenRef.current);
    let attemptToken = startingToken;

    setSetupActive(true);
    setSetupError('');
    setSetupErrorKind('');
    setProfileError(null);
    setProfileLoading(kind !== 'login');
    setLoginLoading(kind === 'login');
    setSetupPhase(kind === 'login' || (kind === 'restore' && attemptToken) ? 'connecting' : 'resources');
    if (kind === 'login') setStatus('Signing in and connecting...');
    else if (kind === 'restore' && attemptToken) setStatus('Signing in and connecting...');
    else setStatus('Checking this computer...');

    return setupControllerRef.current.run(async ({ signal, isCurrent: isAttemptCurrent }) => {
      const isCurrent = () => isCurrentSessionAttempt(
        isAttemptCurrent,
        () => sessionTokenRef.current,
        attemptToken,
      );
      const requireCurrent = () => {
        if (!isCurrent()) {
          const error = new Error('This setup attempt is no longer active.');
          error.name = 'AbortError';
          throw error;
        }
      };

      try {
        let authToken = attemptToken;
        let accountName = ownerUsername || authenticatedUsername || username;

        if (kind === 'login') {
          requireCurrent();
          const { authorizeUrl, statusKey } = await startWebAuthorization({ signal });
          requireCurrent();
          setWebAuthorizationUrl(authorizeUrl);
          // With noopener, window.open returns null even when a window opened,
          // so the result is not checked. The visible link covers a blocked pop-up.
          window.open(authorizeUrl, '_blank', 'noopener,noreferrer');
          setStatus('Waiting for authorization in the browser...');
          const authorization = await pollWebAuthorization({ readStatus: (options) => readWebAuthorizationStatus(statusKey, options), signal });
          requireCurrent();

          authToken = authorization.token;
          accountName = authorization.username;
          attemptToken = authToken;
          sessionTokenRef.current = authToken;
          saveStoredSession(window.sessionStorage, SESSION_KEY, { token: authToken, username: accountName });
          setToken(authToken);
          setUsername(accountName);
          setAuthenticatedUsername(accountName);
          setRegistration(null);
          setWebAuthorizationUrl('');
          requireCurrent();
        }

        if (kind === 'restore' || kind === 'login') {
          if (!authToken) throw localeError('Sign in before connecting this computer.');
          setSetupPhase('connecting');
          setStatus('Signing in and connecting...');
          await bootstrapVpn(authToken, { signal, isCurrent });
          requireCurrent();
        }

        setSetupPhase('resources');
        setProfileLoading(true);
        setStatus('Checking this computer...');
        const localProfile = await refreshLocalProfile({ signal, isCurrent });
        requireCurrent();
        if (!localProfile) throw localeError('This computer profile could not be loaded. Please try again.');

        if (authToken && kind !== 'refresh-profile') {
          setSetupPhase('services');
          setStatus('Preparing this computer...');
          await registerWorker(authToken, localProfile, localProfile.ip, { signal, isCurrent, accountOwner: accountName });
          requireCurrent();
        }

        setSetupError('');
        setSetupErrorKind('');
        setStatus(authToken ? 'This computer is ready to receive tasks.' : 'This computer is ready to connect.');
        return true;
      } catch (err) {
        if (!isCurrent()) return false;
        if (err?.uiMessage?.key === WORKER_BOUND_TO_OTHER_ACCOUNT) {
          // The sign-in was refused, so the page must not stay signed in as the refused account. The status and
          // error fields hold translation keys (strings), like every other message in this component.
          logout(WORKER_BOUND_TO_OTHER_ACCOUNT);
          setSetupError(WORKER_BOUND_TO_OTHER_ACCOUNT);
          setSetupErrorKind(kind);
          return false;
        }
        const loginEstablished = kind === 'login'
          && Boolean(attemptToken)
          && sessionTokenRef.current === attemptToken;
        const userMessage = getWorkerSetupErrorMessage(err, { kind, loginEstablished });
        setSetupError(userMessage);
        setSetupErrorKind(kind);
        if (kind === 'profile' || kind === 'refresh-profile' || kind === 'restore') {
          setProfileError(userMessage);
        }
        setStatus(userMessage);
        return false;
      } finally {
        if (isCurrent()) {
          setSetupActive(false);
          setProfileLoading(false);
          setLoginLoading(false);
          setWebAuthorizationUrl('');
        }
      }
    });
  }

  function retryCurrentSetup() {
    if (token) {
      return runSetup({ kind: 'restore', authToken: token, ownerUsername: authenticatedUsername || username });
    }
    return runSetup({ kind: 'profile' });
  }

  async function handleLogin(event) {
    event.preventDefault();
    if (!backendReady || setupActive) return;
    setDashboard(null);
    setDashboardError('');
    setBenchmark(null);
    setBenchmarkError('');
    setRegistration(null);
    void runSetup({ kind: 'login' });
  }

  function logout(message = 'Signed out') {
    setupControllerRef.current.invalidate();
    clearStoredSession(window.sessionStorage, SESSION_KEY);
    sessionTokenRef.current = '';
    setToken('');
    setAuthenticatedUsername('');
    setDashboard(null);
    setDashboardError('');
    setDashboardLoading(false);
    setBenchmark(null);
    setBenchmarkError('');
    setBenchmarkLoading(false);
    setBenchmarkRerunLoading(false);
    setRegistration(null);
    setWebAuthorizationUrl('');
    setSetupActive(false);
    setSetupError('');
    setSetupErrorKind('');
    setProfileLoading(false);
    setLoginLoading(false);
    setStatus(message);
  }

  async function handleRefresh() {
    if (setupActive || refreshLoading) return;
    setRefreshLoading(true);
    try {
      await runSetup({ kind: 'refresh-profile' });
    } finally {
      setRefreshLoading(false);
    }
  }

  useEffect(() => {
    const controller = new AbortController();
    let active = true;
    setStartupStatus({ state: 'initializing', phase: 'starting', code: null });
    setStartupError(null);
    setBackendReady(false);

    const readStatus = createWorkerStartupStatusReader({
      baseUrl: workerControlBase,
      fetchImpl: fetch,
    });
    void waitForWorkerStartup({
      readStatus,
      signal: controller.signal,
      onStatus: (nextStatus) => {
        if (active) setStartupStatus(nextStatus);
      },
    }).then((readyStatus) => {
      if (!active) return;
      setStartupStatus(readyStatus);
      setBackendReady(true);
      void runSetup(
        initialSession.token && initialSession.username
          ? { kind: 'restore', authToken: initialSession.token, ownerUsername: initialSession.username }
          : { kind: 'profile' },
      );
    }).catch((error) => {
      if (!active || error.kind === 'aborted') return;
      setBackendReady(false);
      setStartupError(error);
    });

    return () => {
      active = false;
      controller.abort();
      setupControllerRef.current.invalidate();
    };
  }, [workerControlBase, startupRetryCount]);

  function retryStartupCheck() {
    setStartupError(null);
    setStartupStatus({ state: 'initializing', phase: 'starting', code: null });
    setBackendReady(false);
    setStartupRetryCount((count) => count + 1);
  }

  const themeToggle = (
    <Button
      type="button"
      variant="ghost"
      size="icon"
      className="theme-toggle"
      onClick={() => setTheme((current) => current === 'dark' ? 'light' : 'dark')}
      aria-label={theme === 'dark' ? t("Switch to light theme") : t("Switch to dark theme")}
      title={theme === 'dark' ? t("Switch to light theme") : t("Switch to dark theme")}
    >
      {theme === 'dark' ? <Sun aria-hidden="true" /> : <Moon aria-hidden="true" />}
    </Button>
  );
  const statusIsError = Boolean(setupError && setupErrorKind === 'login')
    || ['failed', 'cannot', 'could not', 'expired', 'unavailable', 'error'].some((part) => status.toLowerCase().includes(part));

  if (!backendReady) {
    const startupFailureMessage = startupError?.kind === 'failed'
      ? message('Worker startup failed{code}. Restart the Worker app, then check again.', { code: startupError.code ? ` (${startupError.code})` : '' })
      : startupError?.kind === 'timeout'
        ? 'Worker startup is taking longer than expected. Make sure the Worker app is running, then retry.'
        : startupError ? errorMessage(startupError) : '';
    return (
      <main className="app-shell">
        <div className="app-container">
          <header className="app-header">
            <div className="brand-lockup">
              <div className="brand-mark" aria-hidden="true"><span /></div>
              <div className="brand-copy">
                <p className="eyebrow">Hivemind · Worker</p>
                <h1>{t("Worker console")}</h1>
              </div>
            </div>
            <div className="header-actions"><LocaleSelect />{themeToggle}</div>
          </header>
          <LoadingPanel
            phase={startupStatus.phase}
            error={startupFailureMessage}
            onRetry={startupError ? retryStartupCheck : undefined}
            retryLabel={startupError?.kind === 'failed' ? t("Check again") : t("Retry startup")}
            showSkeleton={!startupError}
          />
        </div>
      </main>
    );
  }

  return (
    <main className="app-shell">
      <div className="app-container">
        <header className="app-header">
          <div className="brand-lockup">
            <div className="brand-mark" aria-hidden="true"><span /></div>
            <div className="brand-copy">
              <p className="eyebrow">Hivemind · Worker</p>
              <h1>{t("Worker console")}</h1>
            </div>
          </div>
          <div className="header-actions"><LocaleSelect />
            {token ? (
              <Button type="button" variant="outline" onClick={() => logout()}>
                <LogOut aria-hidden="true" />{t("Sign out")}</Button>
            ) : null}
            {themeToggle}
          </div>
        </header>

        {setupActive ? <LoadingPanel phase={setupPhase} compact /> : null}
        {setupError && token && (setupErrorKind === 'restore' || setupErrorKind === 'login') ? (
          <div className="setup-alert" role="alert">
            <div>
              <strong>{t("Session needs attention")}</strong>
              <p>{t(setupError)}</p>
            </div>
            <Button type="button" variant="outline" onClick={retryCurrentSetup} disabled={setupActive}>
              {setupActive ? t("Connecting…") : t("Retry connection")}
            </Button>
          </div>
        ) : null}

        <Card className="account-card">
          <CardContent className="account-card-content">
            {token ? (
              <div className="signed-in-account">
                <div className="account-avatar" aria-hidden="true"><UserRound /></div>
                <div className="signed-in-copy">
                  <div className="signed-in-heading">
                    <Badge variant="secondary">{t("Signed in")}</Badge>
                    <strong>{authenticatedUsername || username}</strong>
                  </div>
                  <p>{t("This computer reconnects automatically after sign-in.")}</p>
                </div>
              </div>
            ) : (
              <form onSubmit={handleLogin} className="login-form">
                <div className="login-heading">
                  <p className="section-kicker">{t("Account")}</p>
                  <h2>{t("Sign in to connect")}</h2>
                </div>
                <Button type="submit" className="login-submit" disabled={loginLoading || setupActive}>
                  {loginLoading || setupActive ? t("Connecting…") : t("Sign in with browser")}
                </Button>
                <p className="text-sm text-muted-foreground">
                  {t("A browser window opens for sign-in. Log in on the website and press Authorize.")}
                </p>
                {webAuthorizationUrl ? (
                  <p className="text-sm break-all text-muted-foreground">
                    {t("If no window opened, open this link:")}{' '}
                    <a
                      href={webAuthorizationUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="underline underline-offset-2"
                    >
                      {webAuthorizationUrl}
                    </a>
                  </p>
                ) : null}
              </form>
            )}
            {status ? (
              <div className={`account-status${statusIsError ? ' is-error' : ''}`} role={statusIsError ? 'alert' : 'status'}>
                {t(status)}
              </div>
            ) : null}
          </CardContent>
        </Card>

        {token ? (
          <Tabs defaultValue="overview" className="worker-tabs">
            <TabsList className="worker-tabs-list" aria-label={t("Worker console sections")}>
              <TabsTrigger value="overview">{t("Overview")}</TabsTrigger>
              <TabsTrigger value="computer">{t("Computer")}</TabsTrigger>
            </TabsList>
            <TabsContent value="overview" className="worker-tab-content">
              <WorkerDashboard
                dashboard={dashboard}
                account={authenticatedUsername || username}
                dashboardError={dashboardError}
                dashboardLoading={dashboardLoading}
                onRefresh={() => { void dashboardRefreshRef.current?.(); }}
              />
            </TabsContent>
            <TabsContent value="computer" className="worker-tab-content">
              <WorkerComputer
                profile={profile}
                profileLoaded={profileLoaded}
                profileLoading={profileLoading}
                profileError={profileError}
                registration={registration}
                refreshLoading={refreshLoading}
                setupActive={setupActive}
                onRefresh={handleRefresh}
              />
              <div className="computer-benchmark grid gap-4">
                <WorkerSharing workerControlBase={workerControlBase} token={token} backendReady={backendReady} onUnauthorized={logout} />
                <WorkerResources workerControlBase={workerControlBase} token={token} backendReady={backendReady} onUnauthorized={logout} />
                <WorkerBenchmark
                  benchmark={benchmark}
                  benchmarkError={benchmarkError}
                  benchmarkLoading={benchmarkLoading}
                  rerunLoading={benchmarkRerunLoading}
                  onRerun={handleBenchmarkRerun}
                />
              </div>
            </TabsContent>
          </Tabs>
        ) : null}
      </div>
    </main>
  );
}
