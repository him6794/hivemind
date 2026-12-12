"use client";

import { FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { useSearchParams } from "next/navigation";
import { ArrowRight, Eye, EyeOff } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Card, CardContent, CardHeader } from "@/components/ui/card";
import { HiveLogo } from "@/components/site/hive-logo";
import { ThemeToggle } from "@/components/site/theme-toggle";
import { LocaleToggle } from "@/components/site/locale-toggle";
import { TurnstileWidget, type TurnstileHandle } from "@/components/site/turnstile-widget";
import { useI18n } from "@/store/i18n-store";
import {
  AccountApiError,
  approveMasterSignIn,
  approveWorkerSignIn,
  getAccount,
  loginUser,
} from "@/lib/hivemind-api";
import { validateLoginInput } from "@/lib/auth-policy.mjs";
import { accountErrorMessage } from "@/lib/account-policy.mjs";
import { buildWorkerCallbackUrl, parseWorkerAuthorizationQuery } from "@/lib/worker-authorization-policy.mjs";

type Session = { state: "checking" } | { state: "signed-out" } | { state: "signed-in"; username: string };

// The local apps on this computer that sign in through this page.
export type LocalApp = "worker" | "master";

const APP_NAMES: Record<LocalApp, string> = { worker: "Worker", master: "Master" };

function errorCode(error: unknown) {
  return error instanceof AccountApiError ? error.code : "request_failed";
}

// The page a local app opens in the browser. The visitor signs in here, if needed, and then
// chooses Authorize or Cancel. Nothing is sent to the app until Authorize is pressed.
export function AuthorizeLocalAppPage({ app }: { app: LocalApp }) {
  const { locale } = useI18n();
  const zh = locale === "zh";
  const search = useSearchParams();
  // The Master signs in through the Worker's page with app=master (the release Master does this), and
  // then redeems its code at the worker exchange. So the query changes only the wording here. The
  // route alone decides which approve call runs.
  const shownApp: LocalApp = app === "worker" && search.get("app") === "master" ? "master" : app;
  const appName = APP_NAMES[shownApp];
  const authRequest = useMemo(() => parseWorkerAuthorizationQuery(search.toString()), [search]);

  const [session, setSession] = useState<Session>({ state: "checking" });
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [showPassword, setShowPassword] = useState(false);
  const [captchaToken, setCaptchaToken] = useState("");
  const [status, setStatus] = useState("");
  const [busy, setBusy] = useState(false);
  const captcha = useRef<TurnstileHandle>(null);

  useEffect(() => {
    if (!authRequest.ok) return;
    let active = true;
    getAccount()
      .then((data) => {
        if (!active) return;
        const name = typeof data.username === "string" ? data.username : "";
        setSession(name ? { state: "signed-in", username: name } : { state: "signed-out" });
      })
      .catch(() => {
        if (active) setSession({ state: "signed-out" });
      });
    return () => {
      active = false;
    };
  }, [authRequest.ok]);

  async function handleLogin(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (busy) return;
    const validation = validateLoginInput(username, password);
    if (!validation.ok) {
      setStatus(accountErrorMessage(validation.code, locale));
      return;
    }
    if (!captchaToken) {
      setStatus(accountErrorMessage("captcha_required", locale));
      return;
    }
    setBusy(true);
    setStatus(zh ? "登入中..." : "Signing in...");
    try {
      await loginUser(validation.username, password, captchaToken);
      setPassword("");
      setStatus("");
      setSession({ state: "signed-in", username: validation.username });
    } catch (error) {
      setStatus(accountErrorMessage(errorCode(error), locale));
      // A captcha token works once, so the challenge is reset after every failed attempt.
      captcha.current?.reset();
      setCaptchaToken("");
    } finally {
      setBusy(false);
    }
  }

  async function handleAuthorize() {
    if (busy || !authRequest.ok) return;
    setBusy(true);
    setStatus("");
    try {
      const approve = app === "master" ? approveMasterSignIn : approveWorkerSignIn;
      const data = await approve({
        redirectUri: authRequest.redirectUri,
        state: authRequest.state,
        codeChallenge: authRequest.codeChallenge,
      });
      const redirectUrl = typeof data.redirect_url === "string" ? data.redirect_url : "";
      if (!redirectUrl) throw new AccountApiError("No redirect was returned.", "request_failed");
      // Stays busy: the browser leaves this page now.
      setStatus(zh ? `正在返回 ${appName} 視窗…` : `Returning to the ${appName} window...`);
      window.location.assign(redirectUrl);
    } catch (error) {
      if (errorCode(error) === "session_expired" || errorCode(error) === "authentication_required") {
        setSession({ state: "signed-out" });
        setStatus(accountErrorMessage("session_expired", locale));
      } else {
        setStatus(
          zh
            ? `授權失敗，請回到 ${appName} 視窗重試。`
            : `Authorization failed. Go back to the ${appName} window and try again.`,
        );
      }
      setBusy(false);
    }
  }

  function handleCancel() {
    if (!authRequest.ok) return;
    window.location.assign(
      buildWorkerCallbackUrl(authRequest.redirectUri, { error: "access_denied", state: authRequest.state }),
    );
  }

  const destination = authRequest.ok ? new URL(authRequest.redirectUri).host : "";

  return (
    <section className="mx-auto flex min-h-screen w-full max-w-md flex-col justify-center gap-6 px-4 py-12">
      <div className="flex items-center justify-between gap-3">
        <a href="/" aria-label={zh ? "回到首頁" : "Hivemind home"}>
          <HiveLogo withText />
        </a>
        <div className="flex items-center gap-1">
          <ThemeToggle />
          <LocaleToggle />
        </div>
      </div>
      <Card>
        <CardHeader className="space-y-2">
          <h1 className="text-2xl font-semibold tracking-tight">
            {zh ? `授權 ${appName} 登入` : `Authorize ${appName} sign-in`}
          </h1>
          {!authRequest.ok ? (
            <p className="text-sm text-muted-foreground">
              {zh
                ? `這個授權連結不完整或已失效，請回到 ${appName} 視窗重新登入。`
                : `This authorization link is incomplete or has expired. Go back to the ${appName} window and sign in again.`}
            </p>
          ) : session.state === "signed-in" ? (
            <p className="text-sm text-muted-foreground">
              {zh
                ? `這台電腦上的 ${appName} 程式要求使用你的 Hivemind 帳號連線。只有按下「授權」，它才會收到登入狀態。`
                : `The ${appName} app on this computer asks to connect with your Hivemind account. It receives sign-in only after you press Authorize.`}
            </p>
          ) : (
            <p className="text-sm text-muted-foreground">
              {zh ? "請先登入 Hivemind 帳號，再授權這台電腦。" : "Sign in to your Hivemind account, then authorize this computer."}
            </p>
          )}
        </CardHeader>
        <CardContent>
          {!authRequest.ok ? null : session.state === "checking" ? (
            <p aria-live="polite" className="text-sm text-muted-foreground">
              {zh ? "正在確認登入狀態…" : "Checking your sign-in..."}
            </p>
          ) : session.state === "signed-out" ? (
            <form className="space-y-5" onSubmit={handleLogin} aria-busy={busy}>
              <div className="space-y-2">
                <Label htmlFor="authorize-username">{zh ? "使用者名稱" : "Username"}</Label>
                <Input id="authorize-username" className="h-11" value={username} onChange={(event) => setUsername(event.target.value)} autoComplete="username" disabled={busy} required />
              </div>
              <div className="space-y-2">
                <Label htmlFor="authorize-password">{zh ? "密碼" : "Password"}</Label>
                <div className="relative">
                  <Input id="authorize-password" className="h-11 pr-11" type={showPassword ? "text" : "password"} value={password} onChange={(event) => setPassword(event.target.value)} autoComplete="current-password" disabled={busy} required />
                  <Button
                    type="button"
                    variant="ghost"
                    size="icon"
                    className="absolute right-1 top-1/2 size-9 -translate-y-1/2"
                    aria-label={showPassword ? (zh ? "隱藏密碼" : "Hide password") : (zh ? "顯示密碼" : "Show password")}
                    onClick={() => setShowPassword((shown) => !shown)}
                  >
                    {showPassword ? <EyeOff aria-hidden="true" className="size-4" /> : <Eye aria-hidden="true" className="size-4" />}
                  </Button>
                </div>
              </div>
              <TurnstileWidget ref={captcha} onToken={setCaptchaToken} />
              <Button type="submit" disabled={busy} className="h-11 w-full">
                {busy ? (zh ? "登入中..." : "Signing in...") : (zh ? "登入" : "Sign in")}
                <ArrowRight aria-hidden="true" className="size-4" />
              </Button>
              <p aria-live="polite" className="text-sm text-muted-foreground">{status}</p>
            </form>
          ) : (
            <div className="space-y-5">
              <div className="space-y-1 text-sm">
                <p>
                  <span className="text-muted-foreground">{zh ? "帳號：" : "Account: "}</span>
                  <span className="font-medium">{session.username}</span>
                </p>
                <p>
                  <span className="text-muted-foreground">{zh ? "返回位址：" : "Returns to: "}</span>
                  <span className="font-mono">{destination}</span>
                </p>
              </div>
              <div className="flex gap-3">
                <Button type="button" onClick={handleAuthorize} disabled={busy} className="h-11 flex-1">
                  {zh ? "授權" : "Authorize"}
                </Button>
                <Button type="button" variant="outline" onClick={handleCancel} disabled={busy} className="h-11 flex-1">
                  {zh ? "取消" : "Cancel"}
                </Button>
              </div>
              <p aria-live="polite" className="text-sm text-muted-foreground">{status}</p>
            </div>
          )}
        </CardContent>
      </Card>
    </section>
  );
}
