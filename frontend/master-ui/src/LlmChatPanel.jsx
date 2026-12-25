import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Copy, MessageSquare, RefreshCw, Send, ShieldAlert, ShieldCheck, Square } from 'lucide-react';
import { Badge, badgeVariants } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Textarea } from '@/components/ui/textarea';
import { cn } from '@/lib/shadcn-utils';
import { useLocale } from './LocaleProvider.jsx';
import { localeError, message } from './locale.mjs';
import {
  ANSWER_CUT_SHORT,
  DEFAULT_LLM_MODEL,
  answerStats,
  buildLlmRoutingHeaders,
  chooseSelectedModel,
  conversationTurns,
  effectiveMaxTokens,
  formatOpenAiSnippets,
  llmFailure,
  llmHttpError,
  modelTitle,
  normalizeApiBaseUrl,
  parseSseChatChunk,
  requiresPublicPrivacyWarning,
  splitReasoning,
  summarizeOnlineModels,
} from './llmChatPolicy.mjs';

const SELECT_CLASS = 'flex h-9 w-full rounded-md border border-input bg-background px-3 py-1 text-sm';

// A model's reasoning is folded away above its answer.
function MessageText({ msg, active }) {
  const { t } = useLocale();
  const { reasoning, answer, thinking } = msg.role === 'assistant'
    ? splitReasoning(msg.content)
    : { reasoning: '', answer: msg.content, thinking: false };
  return (
    <>
      {reasoning ? (
        <details className="llm-reasoning mb-2 text-xs text-muted-foreground">
          <summary className="cursor-pointer select-none">{t(active && thinking ? 'Thinking…' : 'Reasoning')}</summary>
          <div className="mt-1 whitespace-pre-wrap border-l-2 pl-2">{reasoning}</div>
        </details>
      ) : null}
      <div className="llm-message-text whitespace-pre-wrap">{answer || (active ? '…' : '')}</div>
    </>
  );
}

// `apiBase` is the Master origin the rest of the console calls ('' means this page's own origin).
export function LlmChatPanel({ token, apiBase = '' }) {
  const { t } = useLocale();
  const [models, setModels] = useState([]);
  const [networkStatus, setNetworkStatus] = useState(null);
  const [selectedModel, setSelectedModel] = useState(DEFAULT_LLM_MODEL);
  const [routeMode, setRouteMode] = useState('auto');
  const [targetWorker, setTargetWorker] = useState('');
  const [deviceTag, setDeviceTag] = useState('');
  const [hardware, setHardware] = useState('');
  const [trustTier, setTrustTier] = useState('tier1_public');
  const [overflowPolicy, setOverflowPolicy] = useState('prefer_private_then_public');
  const [ownDevicesOnly, setOwnDevicesOnly] = useState(false);
  // The output limit the user typed. Empty means the default; a value is cut down to the model's limit when sent.
  const [maxTokensText, setMaxTokensText] = useState('');

  const [messages, setMessages] = useState([]);
  const [prompt, setPrompt] = useState('');
  const [streaming, setStreaming] = useState(false);
  const [errorText, setErrorText] = useState(null);
  const [lastPrivacyHeader, setLastPrivacyHeader] = useState('');
  const [lastWorkerId, setLastWorkerId] = useState('');
  const [copiedLabel, setCopiedLabel] = useState('');
  const [copyFailed, setCopyFailed] = useState(false);
  const [loadingModels, setLoadingModels] = useState(false);
  const stopRef = useRef(null);
  // Leaving the console ends the answer, so the Worker stops too.
  useEffect(() => () => stopRef.current?.abort(), []);

  const baseUrl = useMemo(() => normalizeApiBaseUrl(apiBase || window.location.origin), [apiBase]);
  const snippets = useMemo(
    () => formatOpenAiSnippets({ baseUrl, model: selectedModel }),
    [baseUrl, selectedModel],
  );
  const selectedRow = useMemo(() => models.find((m) => m.id === selectedModel) ?? null, [models, selectedModel]);
  const showPublicWarning = useMemo(
    () => requiresPublicPrivacyWarning({ trustTier, overflowPolicy, ownDevicesOnly }),
    [trustTier, overflowPolicy, ownDevicesOnly],
  );

  // Runs when the session or the Master changes, not when the user edits the model name: a refresh
  // must never overwrite a model name that is still being typed.
  const refreshModels = useCallback(async () => {
    if (!token) return;
    setLoadingModels(true);
    setErrorText(null);
    try {
      const headers = { Authorization: `Bearer ${token}` };
      const [modelsRes, statusRes] = await Promise.all([
        fetch(`${apiBase}/v1/models`, { headers }),
        fetch(`${apiBase}/api/network/status`, { headers }).catch(() => null),
      ]);
      if (!modelsRes.ok) throw llmHttpError(modelsRes.status);
      const rows = summarizeOnlineModels(await modelsRes.json());
      setModels(rows);
      setSelectedModel((current) => chooseSelectedModel(current, rows));
      if (statusRes?.ok) setNetworkStatus(await statusRes.json().catch(() => null));
    } catch (err) {
      setErrorText(llmFailure(err));
    } finally {
      setLoadingModels(false);
    }
  }, [token, apiBase]);

  useEffect(() => {
    void refreshModels();
  }, [refreshModels]);

  async function copyText(labelKey, text) {
    try {
      await navigator.clipboard.writeText(text);
      setCopyFailed(false);
      setCopiedLabel(labelKey);
      setTimeout(() => setCopiedLabel(''), 2000);
    } catch {
      setCopiedLabel('');
      setCopyFailed(true);
    }
  }

  async function sendChat(event) {
    event.preventDefault();
    const content = prompt.trim();
    if (!content || streaming || !token) return;

    const nextMessages = [...messages, { role: 'user', content }];
    const stop = new AbortController();
    stopRef.current = stop;
    let assistantText = '';
    let finished = null;
    setMessages([...nextMessages, { role: 'assistant', content: '' }]);
    setPrompt('');
    setStreaming(true);
    setErrorText(null);

    const routingHeaders = buildLlmRoutingHeaders({
      routeMode,
      targetWorker,
      deviceTag,
      hardware,
      ownDevicesOnly,
      trustTier,
      overflowPolicy,
    });

    try {
      const res = await fetch(`${apiBase}/v1/chat/completions`, {
        method: 'POST',
        signal: stop.signal,
        headers: {
          Authorization: `Bearer ${token}`,
          'Content-Type': 'application/json',
          ...routingHeaders,
        },
        body: JSON.stringify({
          model: selectedModel,
          messages: conversationTurns(nextMessages),
          stream: true,
          max_tokens: effectiveMaxTokens(maxTokensText, selectedRow),
        }),
      });

      setLastPrivacyHeader(res.headers.get('X-Hivemind-Data-Privacy') || '');
      setLastWorkerId(res.headers.get('X-Hivemind-Worker-Id') || '');

      if (!res.ok) {
        const body = await res.json().catch(() => ({}));
        throw llmHttpError(res.status, body?.error?.message);
      }

      if (!res.body) {
        const data = await res.json();
        const reply = data?.choices?.[0]?.message?.content ?? '';
        setMessages([...nextMessages, { role: 'assistant', content: reply }]);
        return;
      }

      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = '';

      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        const lines = buffer.split(/\r?\n/);
        buffer = lines.pop() ?? '';
        for (const line of lines) {
          const parsed = parseSseChatChunk(line);
          if (!parsed) continue;
          if (parsed.error) throw parsed.error;
          if (parsed.done) break;
          if (parsed.finishReason) finished = parsed;
          if (parsed.delta) {
            assistantText += parsed.delta;
            setMessages([...nextMessages, { role: 'assistant', content: assistantText }]);
          }
          if (parsed.workerId) {
            setLastWorkerId(parsed.workerId);
          }
        }
      }
      if (!finished) throw localeError(ANSWER_CUT_SHORT);
      setMessages([...nextMessages, {
        role: 'assistant',
        content: assistantText,
        stats: answerStats(finished),
        cutAtLimit: finished.finishReason === 'length',
      }]);
    } catch (err) {
      if (!stop.signal.aborted) setErrorText(llmFailure(err));
      // Keep the part of the answer that already arrived. Without one, the message goes back to the box.
      if (assistantText) {
        setMessages([...nextMessages, { role: 'assistant', content: assistantText }]);
      } else {
        setMessages(messages);
        setPrompt((current) => current || content);
      }
    } finally {
      stopRef.current = null;
      setStreaming(false);
    }
  }

  return (
    <div className="space-y-4">
      <Card>
        <CardHeader className="section-card-header">
          <div>
            <CardTitle className="section-title flex items-center gap-2">
              <MessageSquare aria-hidden="true" className="size-4" />
              {t('LLM Chat & Online Model Pool')}
            </CardTitle>
            <CardDescription>
              {t('OpenAI-compatible streaming chat over your private mesh (Tier 0) or the public mutual-aid pool (Tier 1).')}
            </CardDescription>
          </div>
          <Button type="button" variant="outline" size="sm" onClick={() => void refreshModels()} disabled={loadingModels}>
            <RefreshCw aria-hidden="true" className="size-4" />
            {loadingModels ? t('Refreshing…') : t('Refresh Models')}
          </Button>
        </CardHeader>
        <CardContent className="space-y-4">
          {trustTier === 'tier2_tee' ? (
            <p className="dry-run-note" role="status">
              {t('Tier 2 is reserved and not implemented: no Worker is verified as confidential hardware, so do not rely on it to protect data.')}
            </p>
          ) : null}

          {showPublicWarning ? (
            <div className="flex items-start gap-2 rounded-md border border-amber-500/40 bg-amber-500/10 p-3 text-sm" role="status">
              <ShieldAlert aria-hidden="true" className="mt-0.5 size-4 shrink-0 text-amber-600" />
              <div>
                <strong>{t('Public Pool Privacy Notice:')}</strong>{' '}
                {t('Tier 1 public inference sends prompts in plaintext to contributing Worker nodes. For sensitive data, choose {trust} with {overflow}, or turn on {ownOnly}.', {
                  trust: message('Tier 0 — Private Own-Device Mesh'),
                  overflow: message('Strict Private Only (No Overflow)'),
                  ownOnly: message('Restrict to my own enrolled devices only'),
                })}
              </div>
            </div>
          ) : (
            <div className="flex items-start gap-2 rounded-md border border-emerald-500/40 bg-emerald-500/10 p-3 text-sm" role="status">
              <ShieldCheck aria-hidden="true" className="mt-0.5 size-4 shrink-0 text-emerald-600" />
              <div>
                <strong>{t('Private Mesh Protection Active:')}</strong>{' '}
                {t('Requests are restricted to your own enrolled devices.')}
              </div>
            </div>
          )}

          <div className="grid gap-3 md:grid-cols-4">
            <div>
              <Label htmlFor="llm-model-select">{t('Model')}</Label>
              <Input
                id="llm-model-select"
                list="hivemind-online-models"
                value={selectedModel}
                onChange={(e) => setSelectedModel(e.target.value)}
                placeholder={DEFAULT_LLM_MODEL}
              />
              <datalist id="hivemind-online-models">
                {models.map((m) => (
                  <option key={m.id} value={m.id}>{`${modelTitle(m)} (${t('{count} online', { count: m.onlineWorkers })})`}</option>
                ))}
              </datalist>
              {selectedRow?.quantization ? (
                <p className="mt-1 text-xs text-muted-foreground">{t('Quantization: {value}', { value: selectedRow.quantization })}</p>
              ) : null}
            </div>
            <div>
              <Label htmlFor="llm-max-tokens">{t('Max output tokens')}</Label>
              <Input
                id="llm-max-tokens"
                type="number"
                min={1}
                max={selectedRow?.maxOutputTokens ?? undefined}
                step={1}
                value={maxTokensText}
                onChange={(e) => setMaxTokensText(e.target.value)}
                onBlur={() => setMaxTokensText(String(effectiveMaxTokens(maxTokensText, selectedRow)))}
                placeholder={String(effectiveMaxTokens('', selectedRow))}
              />
              {selectedRow?.maxOutputTokens ? (
                <p className="mt-1 text-xs text-muted-foreground">
                  {t('Up to {count} output tokens, set by the RAM or VRAM of the Workers that serve this model.', { count: selectedRow.maxOutputTokens })}
                </p>
              ) : null}
            </div>
            <div>
              <Label htmlFor="llm-trust-tier">{t('Trust Tier')}</Label>
              <select
                id="llm-trust-tier"
                className={SELECT_CLASS}
                value={trustTier}
                onChange={(e) => setTrustTier(e.target.value)}
              >
                <option value="tier1_public">{t('Tier 1 — Public Mutual-Aid Pool')}</option>
                <option value="tier0_private">{t('Tier 0 — Private Own-Device Mesh')}</option>
                <option value="tier2_tee">{t('Tier 2 — Confidential TEE (not available yet)')}</option>
              </select>
            </div>
            <div>
              <Label htmlFor="llm-overflow">{t('Overflow Policy')}</Label>
              <select
                id="llm-overflow"
                className={SELECT_CLASS}
                value={overflowPolicy}
                onChange={(e) => setOverflowPolicy(e.target.value)}
              >
                <option value="prefer_private_then_public">{t('Prefer Private, Overflow to Public')}</option>
                <option value="strict_private">{t('Strict Private Only (No Overflow)')}</option>
              </select>
            </div>
          </div>

          <div className="grid gap-3 md:grid-cols-4">
            <div>
              <Label htmlFor="llm-route-mode">{t('Route Mode')}</Label>
              <select
                id="llm-route-mode"
                className={SELECT_CLASS}
                value={routeMode}
                onChange={(e) => setRouteMode(e.target.value)}
              >
                <option value="auto">{t('Auto (Optimal)')}</option>
                <option value="manual">{t('Manual Target')}</option>
              </select>
            </div>
            <div>
              <Label htmlFor="llm-target-worker">{t('Target Worker ID')}</Label>
              <Input
                id="llm-target-worker"
                value={targetWorker}
                onChange={(e) => setTargetWorker(e.target.value)}
                placeholder={t('optional worker_id')}
              />
            </div>
            <div>
              <Label htmlFor="llm-device-tag">{t('Device Tag')}</Label>
              <Input
                id="llm-device-tag"
                value={deviceTag}
                onChange={(e) => setDeviceTag(e.target.value)}
                placeholder={t('e.g. home-rtx4090')}
              />
            </div>
            <div>
              <Label htmlFor="llm-hardware">{t('Hardware Filter')}</Label>
              <select
                id="llm-hardware"
                className={SELECT_CLASS}
                value={hardware}
                onChange={(e) => setHardware(e.target.value)}
              >
                <option value="">{t('Any Hardware')}</option>
                <option value="gpu">{t('GPU Only')}</option>
                <option value="cpu">{t('CPU Only')}</option>
                <option value="npu">{t('NPU Only')}</option>
              </select>
            </div>
          </div>

          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={ownDevicesOnly}
              onChange={(e) => setOwnDevicesOnly(e.target.checked)}
            />
            <span>
              {t('Restrict to my own enrolled devices only')} (<code>X-Hivemind-Own-Devices-Only</code>)
            </span>
          </label>

          {models.length > 0 ? (
            <div className="flex flex-wrap gap-2">
              {models.map((m) => (
                <button
                  key={m.id}
                  type="button"
                  className={cn(badgeVariants({ variant: m.status === 'online' ? 'default' : 'secondary' }), 'cursor-pointer')}
                  onClick={() => setSelectedModel(m.id)}
                >
                  {modelTitle(m)} · {t('{count} online', { count: m.onlineWorkers })}
                </button>
              ))}
            </div>
          ) : (
            <p className="text-xs text-muted-foreground">
              {networkStatus
                ? t('Online workers: {count}', { count: networkStatus.online_workers ?? 0 })
                : t('No online LLM models reported yet — start a Worker with an approved model or enter a model ID.')}
            </p>
          )}

          <div className="max-h-72 space-y-2 overflow-y-auto rounded-md border p-3">
            {messages.length === 0 ? (
              <p className="text-sm text-muted-foreground">{t('Send a prompt to start streaming from Hivemind.')}</p>
            ) : (
              messages.map((msg, idx) => (
                <div
                  key={`${msg.role}-${idx}`}
                  className={msg.role === 'user' ? 'min-w-0 rounded-md bg-muted/60 p-2 text-sm' : 'min-w-0 rounded-md border p-2 text-sm'}
                >
                  <div className="mb-1 text-xs font-semibold uppercase text-muted-foreground">
                    {t(msg.role === 'user' ? 'You' : 'Assistant')}
                  </div>
                  <MessageText msg={msg} active={streaming && idx === messages.length - 1} />
                  {msg.cutAtLimit ? (
                    <p className="mt-1 text-xs text-amber-700 dark:text-amber-400" role="status">{t('The answer stopped at the output limit. Raise Max output tokens for a longer one.')}</p>
                  ) : null}
                  {msg.stats ? (
                    <div className="llm-answer-stats mt-1 flex flex-wrap gap-3 text-xs text-muted-foreground">
                      {msg.stats.tokens ? <span>{t('{count} tokens', { count: msg.stats.tokens })}</span> : null}
                      {msg.stats.rate ? <span>{t('{rate} tokens/s', { rate: msg.stats.rate })}</span> : null}
                      {msg.stats.firstTokenSeconds ? <span>{t('First token after {seconds} s', { seconds: msg.stats.firstTokenSeconds })}</span> : null}
                    </div>
                  ) : null}
                </div>
              ))
            )}
          </div>

          {lastWorkerId || lastPrivacyHeader ? (
            <div className="flex flex-wrap gap-2 text-xs text-muted-foreground">
              {lastWorkerId ? <span>{t('Worker: {id}', { id: lastWorkerId })}</span> : null}
              {lastPrivacyHeader ? <span>{t('Privacy header: {value}', { value: lastPrivacyHeader })}</span> : null}
            </div>
          ) : null}

          {errorText ? (
            <p className="field-error" role="alert">{t(errorText)}</p>
          ) : null}

          <form onSubmit={(e) => void sendChat(e)} className="space-y-2">
            <Textarea
              id="llm-prompt"
              aria-label={t('Ask anything…')}
              value={prompt}
              onChange={(e) => setPrompt(e.target.value)}
              placeholder={t('Ask anything…')}
              rows={3}
            />
            <div className="flex items-center gap-2">
              <Button type="submit" disabled={streaming || !prompt.trim()}>
                <Send aria-hidden="true" className="size-4" />
                {streaming ? t('Streaming…') : t('Send Message')}
              </Button>
              {streaming ? (
                <Button type="button" variant="outline" onClick={() => stopRef.current?.abort()}>
                  <Square aria-hidden="true" className="size-4" />
                  {t('Stop')}
                </Button>
              ) : null}
              <Button
                type="button"
                variant="outline"
                onClick={() => {
                  setMessages([]);
                  setErrorText(null);
                }}
                disabled={streaming}
              >
                {t('Clear Chat')}
              </Button>
            </div>
          </form>
        </CardContent>
      </Card>

      <Card>
        <CardHeader className="section-card-header">
          <div>
            <CardTitle className="section-title">{t('OpenAI-Compatible API Integration')}</CardTitle>
            <CardDescription>
              {t('Use your Master endpoint directly with Python {openai}, JS/TS SDK, Continue.dev, Cline, or Open WebUI.', { openai: 'openai' })}
            </CardDescription>
          </div>
          {copiedLabel ? <Badge variant="secondary">{t('Copied {label}', { label: message(copiedLabel) })}</Badge> : null}
        </CardHeader>
        <CardContent className="space-y-3">
          <div className="flex flex-wrap items-center gap-2">
            <code className="rounded bg-muted px-2 py-1 text-xs">{snippets.baseUrl}</code>
            <Button type="button" variant="outline" size="sm" onClick={() => void copyText('Base URL', snippets.baseUrl)}>
              <Copy aria-hidden="true" className="size-3.5" />
              {t('Copy Base URL')}
            </Button>
            <Button type="button" variant="outline" size="sm" onClick={() => void copyText('Python Snippet', snippets.python)}>
              <Copy aria-hidden="true" className="size-3.5" />
              {t('Copy Python')}
            </Button>
            <Button type="button" variant="outline" size="sm" onClick={() => void copyText('JS Snippet', snippets.javascript)}>
              <Copy aria-hidden="true" className="size-3.5" />
              {t('Copy JS/TS')}
            </Button>
            <Button type="button" variant="outline" size="sm" onClick={() => void copyText('curl Command', snippets.curl)}>
              <Copy aria-hidden="true" className="size-3.5" />
              {t('Copy curl')}
            </Button>
          </div>
          {copyFailed ? (
            <p className="field-error" role="alert">{t('Could not copy the text. Select it and copy it by hand.')}</p>
          ) : null}
          <pre className="overflow-x-auto rounded-md bg-muted p-3 text-xs">{snippets.python}</pre>
        </CardContent>
      </Card>
    </div>
  );
}
