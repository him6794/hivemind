import { useCallback, useEffect, useState } from 'react';
import { AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogTitle } from '@/components/ui/alert-dialog';
import { Badge } from '@/components/ui/badge';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { useLocale } from './LocaleProvider.jsx';
import { errorMessage, message } from './locale.mjs';
import { buildTokenRequest, tokenState } from './tokenPolicy.mjs';

const STATE_LABELS = { active: 'Active', expired: 'Expired', revoked: 'Revoked' };

export function TokensPanel({ token, api, active }) {
  const { t } = useLocale();
  const [tokens, setTokens] = useState([]);
  const [name, setName] = useState('');
  const [days, setDays] = useState('');
  const [created, setCreated] = useState('');
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(false);
  const [pendingRevoke, setPendingRevoke] = useState(null);

  const refresh = useCallback(async () => {
    try {
      const { ok, data } = await api('GET', '/api/tokens', undefined, token);
      if (!ok || data.success === false) throw new Error(data.message);
      setTokens(data.tokens ?? []);
      setError(null);
    } catch (failure) {
      setError(errorMessage(failure, 'API tokens could not be loaded.'));
    }
  }, [api, token]);

  useEffect(() => {
    if (active) void refresh();
  }, [active, refresh]);

  useEffect(() => { setCreated(''); }, [token]);

  async function create(event) {
    event.preventDefault();
    const request = buildTokenRequest({ name, days });
    if (request.error) return setError(request.error);
    setBusy(true);
    try {
      const { ok, data } = await api('POST', '/api/tokens', request.body, token);
      if (!ok || data.success === false) throw new Error(data.message);
      setName('');
      await refresh();
      setCreated(data.api_token);
    } catch (failure) {
      setError(errorMessage(failure, 'The token was not created.'));
    } finally {
      setBusy(false);
    }
  }

  async function revoke(id) {
    setPendingRevoke(null);
    try {
      const { ok, data } = await api('DELETE', `/api/tokens/${encodeURIComponent(id)}`, undefined, token);
      if (!ok || data.success === false) throw new Error(data.message);
      await refresh();
    } catch (failure) {
      setError(errorMessage(failure, 'The token was not revoked.'));
    }
  }

  return (
    <Card>
      <CardHeader className="section-card-header">
        <div>
          <CardTitle className="section-title" role="heading" aria-level="2">{t('API tokens')}</CardTitle>
          <CardDescription>{t('Long-lived tokens for the SDK, the CLI and OpenAI-compatible tools.')}</CardDescription>
        </div>
      </CardHeader>
      <CardContent className="space-y-3">
        {error ? <p className="field-error" role="alert">{t(error)}</p> : null}
        <form className="flex flex-wrap items-end gap-2" onSubmit={create}>
          <div className="space-y-1">
            <Label htmlFor="token-name">{t('Name')}</Label>
            <Input id="token-name" value={name} maxLength={64} onChange={(e) => setName(e.target.value)} />
          </div>
          <div className="space-y-1">
            <Label htmlFor="token-days">{t('Valid for days (optional)')}</Label>
            <Input id="token-days" inputMode="numeric" value={days} onChange={(e) => setDays(e.target.value)} />
          </div>
          <Button type="submit" disabled={busy}>{t('Create token')}</Button>
        </form>
        {created ? (
          <div className="rounded-md border p-3 space-y-1" role="status">
            <p className="text-sm">{t('Copy this token now. It is not shown again.')}</p>
            <code className="block break-all text-xs">{created}</code>
            <Button type="button" variant="outline" size="sm" onClick={() => setCreated('')}>{t('I have copied it')}</Button>
          </div>
        ) : null}
        {tokens.length === 0 ? <p className="form-note">{t('No API tokens yet.')}</p> : null}
        {tokens.map((row) => {
          const state = tokenState(row);
          return (
            <div key={row.token_id} className="flex flex-wrap items-center justify-between gap-2 rounded-md border p-2 text-sm">
              <span>
                <strong>{row.name}</strong> <code className="text-xs">{row.token_prefix}…</code>
              </span>
              <span className="flex items-center gap-2">
                <Badge variant={state === 'active' ? 'default' : 'secondary'}>{t(STATE_LABELS[state])}</Badge>
                {state === 'active' ? (
                  <Button type="button" variant="outline" size="sm" onClick={() => setPendingRevoke(row)}>{t('Revoke')}</Button>
                ) : null}
              </span>
            </div>
          );
        })}
      </CardContent>
      <AlertDialog open={!!pendingRevoke} onOpenChange={(open) => { if (!open) setPendingRevoke(null); }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t('Revoke this token?')}</AlertDialogTitle>
            <AlertDialogDescription>{t('Programs using {name} will stop working. This cannot be undone.', { name: { raw: pendingRevoke?.name ?? '' } })}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t('Keep token')}</AlertDialogCancel>
            <AlertDialogAction onClick={() => void revoke(pendingRevoke.token_id)}>{t('Revoke')}</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </Card>
  );
}
