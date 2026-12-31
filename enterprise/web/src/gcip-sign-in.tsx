// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { useEffect, useRef, useState } from "react";
import {
  createClient,
  type GcipClient,
  type GcipClientConfig,
  type TotpEnrollment,
} from "./gcip-sdk";
import { clearEnrollIntent, hasEnrollIntent } from "./gcip-intent";
import {
  EMAIL_UNVERIFIED,
  ENROLLMENT_REQUIRED,
  SECOND_FACTOR_REQUIRED,
  SECOND_FACTOR_UNSUPPORTED,
} from "./gcip-errors";
import { federatedWays } from "./gcip-providers";
import { clearGcipStorage } from "./gcip-storage";
import { QrCode } from "./qr-code";
import type { Locale } from "@/ui";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { AuthCard } from "@/shell/auth-card";
import { Loading, Notice } from "@/components/patterns";
import { clearEmailHint, EMAIL_KEY, takeEmailHint } from "./gcip-email-hint";

const copy = {
  "en-US": {
    title: "Sign in to Aidash",
    next: "Continue",
    email: "Email address",
    password: "Password",
    signIn: "Sign in",
    register: "Create account",
    verification: "Verify your email using the link we sent, then sign in.",
    verificationFailed:
      "Account created, but the verification email couldn't be delivered. Enter your password to resend it.",
    resend: "Resend verification email",
    resendError:
      "Couldn't deliver the verification email. Enter your password and try again.",
    verified: "Email already verified. Sign in to continue.",
    unverified:
      "Your email address isn't verified yet. Open the link in your inbox, or enter your password to request a new one.",
    provider: (name: string) => `Continue with ${name}`,
    opening: (name: string) => `Connecting to ${name}…`,
    error: "Couldn't sign you in. Please try again.",
    loading: "Preparing sign-in…",
    notFound:
      "No sign-in method matched that address. Double-check your input or contact your administrator.",
    challengeTitle: "2-step verification",
    challengeHint:
      "Enter the 6-digit code from your authenticator app to complete sign-in.",
    enrollTitle: "Configure 2-step verification",
    enrollHint:
      "2-step verification is required for this account. Scan the QR code with an authenticator app and enter the 6-digit code.",
    enrollOptional:
      "Scan the QR code with an authenticator app and enter the 6-digit code below.",
    qr: "Authenticator setup QR code",
    secret: "Manual setup key",
    openApp: "Open authenticator app",
    preparing: "Setting up 2-step verification…",
    code: "6-digit code",
    verify: "Verify",
    cancel: "Cancel",
    startOver: "Start over",
    wrongCode:
      "Invalid verification code. Check your authenticator app and try again.",
    expired: "Verification session expired. Start over to sign in again.",
    tooManyAttempts:
      "Too many failed attempts. Wait a few minutes before entering a new code.",
    unsupportedFactor:
      "Your account uses a second factor not supported on this page. Contact your administrator.",
    notEnabled:
      "2-step verification isn't enabled for this sign-in provider. Contact your administrator.",
    codeFailed: "Verification couldn't be completed. Please try again.",
  },
  "ja-JP": {
    title: "Aidash にサインイン",
    next: "次へ",
    email: "メールアドレス",
    password: "パスワード",
    signIn: "サインイン",
    register: "アカウント作成",
    verification:
      "送信した確認メール内のリンクから認証を完了し、再度サインインしてください。",
    verificationFailed:
      "アカウントは作成されましたが、確認メールの送信に失敗しました。パスワードを入力して再送信してください。",
    resend: "確認メールを再送信",
    resendError:
      "確認メールを送信できませんでした。パスワードを入力して再試行してください。",
    verified: "メールアドレスは認証済みです。そのままサインインしてください。",
    unverified:
      "メールアドレスの認証が未完了です。受信したメールのリンクを開くか、パスワードを入力して確認メールを再送信してください。",
    provider: (name: string) => `${name} で続行`,
    opening: (name: string) => `${name} へ接続中…`,
    error: "サインインに失敗しました。もう一度お試しください。",
    loading: "サインイン画面を読み込み中…",
    notFound:
      "該当するサインイン方法が見つかりません。入力内容を確認するか、管理者へお問い合わせください。",
    challengeTitle: "2 段階認証",
    challengeHint:
      "認証アプリに表示された 6 桁のコードを入力してサインインを完了してください。",
    enrollTitle: "2 段階認証を設定",
    enrollHint:
      "このアカウントでは 2 段階認証が必須です。認証アプリで QR コードを読み取り、6 桁のコードを入力してください。",
    enrollOptional:
      "認証アプリで QR コードを読み取り、表示された 6 桁のコードを入力してください。",
    qr: "認証アプリ登録用 QR コード",
    secret: "手動入力用セットアップキー",
    openApp: "認証アプリで開く",
    preparing: "2 段階認証を準備中…",
    code: "6 桁の確認コード",
    verify: "認証する",
    cancel: "キャンセル",
    startOver: "最初からやり直す",
    wrongCode:
      "確認コードが正しくありません。認証アプリの表示を確認して再入力してください。",
    expired:
      "認証セッションの有効期限が切れました。最初からサインインし直してください。",
    tooManyAttempts:
      "試行回数が上限を超えました。数分待ってから新しいコードを入力してください。",
    unsupportedFactor:
      "この画面では対応していない 2 段階認証方式が設定されています。管理者へお問い合わせください。",
    notEnabled:
      "このサインイン方式では 2 段階認証が無効になっています。管理者へお問い合わせください。",
    codeFailed: "認証処理に失敗しました。もう一度お試しください。",
  },
} as const;
type Message =
  | "verification"
  | "unverified"
  | "verificationFailed"
  | "resendError"
  | "verified"
  | "error";
/** Only these say that there is an address left to verify. */
const awaitsVerification: Message[] = [
  "verification",
  "verificationFailed",
  "unverified",
  "resendError",
];
type CodeError =
  | "wrongCode"
  | "expired"
  | "tooManyAttempts"
  | "unsupportedFactor"
  | "notEnabled"
  | "codeFailed";
// Where a sign-in stands when GCIP still wants a second factor.
type Step = "challenge" | "enroll";
const codeOf = (error: unknown) => {
  return typeof error === "object" && error !== null && "code" in error
    ? error.code
    : undefined;
};
const stepOf = (error: unknown): Step | undefined => {
  const code = codeOf(error);
  if (code === SECOND_FACTOR_REQUIRED) return "challenge";
  return code === ENROLLMENT_REQUIRED ? "enroll" : undefined;
};
// A restart is the only way forward when the pending sign-in itself is gone.
const RESTART: CodeError[] = ["expired", "unsupportedFactor", "notEnabled"];
const codeErrorOf = (error: unknown): CodeError => {
  switch (codeOf(error)) {
    case "auth/invalid-verification-code":
      return "wrongCode";
    case "auth/code-expired":
    case "auth/invalid-multi-factor-session":
    case "auth/missing-multi-factor-session":
    case "auth/user-token-expired":
    case "auth/requires-recent-login":
      return "expired";
    case "auth/too-many-requests":
      return "tooManyAttempts";
    case SECOND_FACTOR_UNSUPPORTED:
      return "unsupportedFactor";
    case "auth/operation-not-allowed":
    case "auth/unsupported-first-factor":
      return "notEnabled";
    default:
      return "codeFailed";
  }
};
// Exchange a fresh GCIP ID token for the opaque Aidash session.
const exchange = async (state: string, token: string) => {
  const response = await fetch("/auth/gcip/exchange", {
    method: "POST",
    credentials: "same-origin",
    cache: "no-store",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ state, id_token: token }),
  });
  if (!response.ok) throw new Error();
  const result: { return_to: string } = await response.json();
  // The server owns the destination; keep a final same-origin path guard.
  if (
    !result.return_to.startsWith("/") ||
    result.return_to.startsWith("//") ||
    result.return_to.includes("\\") ||
    // Browsers drop tabs and newlines while parsing, so `/\t/host` is `//host`.
    /\p{Cc}/u.test(result.return_to)
  )
    throw new Error();
  return result.return_to;
};
const release = async (client: GcipClient | undefined) => {
  try {
    await client?.close();
  } finally {
    await clearGcipStorage();
  }
};
const federated = async (
  client: GcipClient,
  provider: string,
  loginHint?: string,
) => {
  try {
    return await client.popup(provider, loginHint);
  } catch (error) {
    const blocked =
      typeof error === "object" &&
      error !== null &&
      "code" in error &&
      error.code === "auth/popup-blocked";
    if (!blocked) throw error;
    // The URL keeps the transaction state across the provider round trip.
    return client.redirect(provider, loginHint);
  }
};
/** Marks a transaction whose only provider was opened without asking. */
const OPENED_KEY = "aidash.gcip.opened";
/**
 * Whether to go straight to the only provider. It happens once for each
 * transaction: someone who comes back without signing in gets the button.
 */
const mayOpenDirectly = (state: string): boolean => {
  try {
    if (sessionStorage.getItem(OPENED_KEY) === state) return false;
    sessionStorage.setItem(OPENED_KEY, state);
    return true;
  } catch {
    return false;
  }
};
const GcipSignIn = ({
  locale,
  setLocale,
}: {
  locale: Locale;
  setLocale: (locale: Locale) => void;
}) => {
  const text = copy[locale];
  const params = new URLSearchParams(window.location.search);
  const state = params.get("state");
  const returnTo = params.get("return_to");
  const notFound = params.get("error") === "not_found";
  // Read during the first render so it happens before any await. Without a
  // state, discovery failed (or never ran), so any handoff left is stale.
  const [loginHint] = useState(() => {
    if (state) return takeEmailHint();
    clearEmailHint();
    return "";
  });
  // Settings asks to enroll a second factor through this same sign-in. Like the
  // email hint, a leftover intent without a transaction is stale.
  const [enroll] = useState(() => {
    if (state) return hasEnrollIntent();
    clearEnrollIntent();
    return false;
  });
  const [config, setConfig] = useState<GcipClientConfig>();
  // A client whose first factor succeeded stays open while GCIP awaits a code.
  const pending = useRef<GcipClient>(undefined);
  const [step, setStep] = useState<Step>();
  const [enrollment, setEnrollment] = useState<TotpEnrollment>();
  const [code, setCode] = useState("");
  const [codeError, setCodeError] = useState<CodeError>();
  const [email, setEmail] = useState(loginHint);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  /** The only provider, while the page goes there by itself. */
  const [opening, setOpening] = useState<string>();
  // Store the copy key, not localized text, so the redirect recovery effect
  // never depends on the locale and a language switch re-renders the notice.
  const [message, setMessage] = useState<Message>();
  // Keep the client for the second factor, or report that it must be closed.
  const hold = (client: GcipClient, error: unknown) => {
    const next = stepOf(error);
    if (!next) return false;
    pending.current = client;
    setStep(next);
    setEnrollment(undefined);
    setCode("");
    setCodeError(undefined);
    if (next === "enroll")
      client.startEnrollment().then(setEnrollment, (failure) => {
        setCodeError(codeErrorOf(failure));
        void leave();
      });
    return true;
  };
  const leave = async () => {
    const client = pending.current;
    pending.current = undefined;
    setStep(undefined);
    setEnrollment(undefined);
    await release(client).catch(() => {});
  };
  // Close a client left pending on unmount. Without one this must not touch
  // storage: a redirect return still has to read Firebase's pending flag.
  useEffect(
    () => () => {
      // The ref holds the client current at unmount, which is the point.
      const client = pending.current;
      if (client) void release(client).catch(() => {});
    },
    [],
  );
  useEffect(() => {
    if (!state) return;
    const controller = new AbortController();
    const load = async () => {
      const response = await fetch(
        `/auth/gcip/transaction?state=${encodeURIComponent(state)}`,
        {
          credentials: "same-origin",
          cache: "no-store",
          signal: controller.signal,
        },
      );
      if (!response.ok) throw new Error();
      const loaded = (await response.json()) as GcipClientConfig;
      if (controller.signal.aborted) return;
      // A redirect sign-in returns to this URL; finish it before showing the form.
      let destination: string | undefined;
      let failed = false;
      let held: unknown;
      const client = createClient(loaded, { enroll });
      const [only, ...others] = federatedWays(loaded.providers);
      const alone =
        others.length === 0 && !loaded.providers.includes("password");
      try {
        const token = await client.redirectResult();
        if (token) destination = await exchange(state, token);
        else if (
          only &&
          alone &&
          !controller.signal.aborted &&
          mayOpenDirectly(state)
        ) {
          setOpening(only.name);
          // A popup would need a click first; this leaves the page.
          await client.redirect(only.id, loginHint || undefined);
        }
      } catch (error) {
        if (stepOf(error)) held = error;
        else failed = true;
      } finally {
        if (!held || controller.signal.aborted)
          await release(client).catch(() => {});
      }
      if (destination) {
        clearEnrollIntent();
        window.location.assign(destination);
        return;
      }
      if (controller.signal.aborted) return;
      setOpening(undefined);
      setConfig(loaded);
      if (held) hold(client, held);
      else if (failed) setMessage("error");
    };
    load().catch(() => {
      if (controller.signal.aborted) return;
      // An unusable transaction (e.g. expired on redirect return) never reaches
      // a client; still drop any pending-redirect state Firebase left behind.
      void clearGcipStorage().catch(() => {});
      setMessage("error");
    });
    return () => controller.abort();
    // `hold` and `leave` only touch state and refs that outlive an effect run.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [state, enroll, loginHint]);
  const authenticate = async (
    provider?: string,
    action: "sign-in" | "register" | "resend" = "sign-in",
  ) => {
    if (!config || !state || busy) return;
    setBusy(true);
    setMessage(undefined);
    let client: GcipClient | undefined;
    let held = false;
    try {
      client = createClient(config, { enroll });
      if (action === "register") {
        const sent = await client.register(email, password);
        setMessage(sent ? "verification" : "verificationFailed");
        return;
      }
      if (action === "resend") {
        const sent = await client.resend(email, password);
        setMessage(sent ? "verification" : "verified");
        return;
      }
      const token = provider
        ? await federated(client, provider, loginHint || undefined)
        : await client.password(email, password);
      const destination = await exchange(state, token);
      // The exchange consumed the transaction; cleanup must not block navigation.
      clearEnrollIntent();
      await release(client).catch(() => {});
      window.location.assign(destination);
    } catch (error) {
      held = client !== undefined && hold(client, error);
      if (!held)
        setMessage(
          codeOf(error) === EMAIL_UNVERIFIED
            ? "unverified"
            : action === "resend"
              ? "resendError"
              : "error",
        );
    } finally {
      setPassword("");
      if (!held) await release(client).catch(() => {});
      setBusy(false);
    }
  };
  const verify = async () => {
    const client = pending.current;
    if (!client || !state || !step || busy) return;
    setBusy(true);
    setCodeError(undefined);
    let token: string;
    try {
      token =
        step === "challenge"
          ? await client.resolveSecondFactor(code)
          : await client.finishEnrollment(code);
    } catch (error) {
      // A challenge answered with an enrollment intent continues to enrollment.
      if (step === "challenge" && stepOf(error) === "enroll") {
        hold(client, error);
        setBusy(false);
        return;
      }
      const failure = codeErrorOf(error);
      setCode("");
      setBusy(false);
      if (RESTART.includes(failure)) await leave();
      setCodeError(failure);
      return;
    }
    try {
      const destination = await exchange(state, token);
      clearEnrollIntent();
      pending.current = undefined;
      await release(client).catch(() => {});
      window.location.assign(destination);
    } catch {
      // A rejected exchange leaves nothing to retry with this client.
      await leave();
      setMessage("error");
      setBusy(false);
    }
  };
  const ways = federatedWays(config?.providers ?? []);
  const field = "grid gap-1.5 text-xs font-medium text-muted-foreground";
  return (
    <AuthCard
      title={
        step === "challenge"
          ? text.challengeTitle
          : step === "enroll"
            ? text.enrollTitle
            : text.title
      }
      titleId="sign-in-title"
      action={(["ja-JP", "en-US"] as const).map((value) => (
        <Button
          key={value}
          variant="ghost"
          size="sm"
          aria-pressed={locale === value}
          className="aria-pressed:bg-raised aria-pressed:text-foreground"
          onClick={() => setLocale(value)}
        >
          {value === "ja-JP" ? "日本語" : "English"}
        </Button>
      ))}
    >
      {!state ? (
        <div className="grid gap-3">
          {notFound && <Notice role="alert">{text.notFound}</Notice>}
          <form
            className="grid gap-3"
            method="post"
            action="/auth/login"
            onSubmit={(event) => {
              event.preventDefault();
              if (busy) return;
              setBusy(true);
              setMessage(undefined);
              const address = email.trim();
              const body = new URLSearchParams({ email: address });
              if (returnTo) body.set("return_to", returnTo);
              // Follow the 303 here so the email handoff is stored only
              // when discovery succeeded (the redirect carries a state).
              // Errors answered directly (429, 400) never leave it behind.
              fetch("/auth/login", {
                method: "POST",
                body,
                credentials: "same-origin",
              })
                .then((response) => {
                  const next = new URL(response.url);
                  if (
                    !response.ok ||
                    !response.redirected ||
                    next.origin !== window.location.origin
                  )
                    throw new Error("discovery failed");
                  if (next.searchParams.has("state")) {
                    try {
                      sessionStorage.setItem(EMAIL_KEY, address);
                    } catch {
                      // Prefill is a convenience; continue without it.
                    }
                  }
                  window.location.assign(next.pathname + next.search);
                })
                .catch(() => {
                  setBusy(false);
                  setMessage("error");
                });
            }}
          >
            <label className={field}>
              {text.email}
              <Input
                type="email"
                name="email"
                required
                value={email}
                autoComplete="username"
                onChange={(event) => setEmail(event.target.value)}
              />
            </label>
            {returnTo && (
              <input type="hidden" name="return_to" value={returnTo} />
            )}
            <Button type="submit" size="lg" disabled={busy}>
              {text.next}
            </Button>
          </form>
        </div>
      ) : step ? (
        <form
          className="grid gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            void verify();
          }}
        >
          <p className="text-sm text-muted-foreground">
            {step === "challenge"
              ? text.challengeHint
              : config?.mfa_mandatory
                ? text.enrollHint
                : text.enrollOptional}
          </p>
          {step === "enroll" &&
            (enrollment ? (
              <div className="grid gap-1.5 text-xs font-medium text-muted-foreground">
                <QrCode value={enrollment.uri} label={text.qr} />
                {text.secret}
                <code
                  data-testid="totp-secret"
                  className="break-all rounded-md border border-border bg-raised px-2 py-1.5 font-mono text-sm text-foreground"
                >
                  {enrollment.secret}
                </code>
                <a className="text-foreground underline" href={enrollment.uri}>
                  {text.openApp}
                </a>
              </div>
            ) : (
              !codeError && <Loading>{text.preparing}</Loading>
            ))}
          <label className={field}>
            {text.code}
            <Input
              required
              value={code}
              inputMode="numeric"
              autoComplete="one-time-code"
              pattern="[0-9]{6}"
              maxLength={6}
              disabled={step === "enroll" && !enrollment}
              aria-invalid={codeError === "wrongCode"}
              aria-describedby={codeError ? "totp-error" : undefined}
              onChange={(event) => setCode(event.target.value.trim())}
            />
          </label>
          <Button
            type="submit"
            size="lg"
            disabled={
              busy || code.length !== 6 || (step === "enroll" && !enrollment)
            }
          >
            {text.verify}
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            disabled={busy}
            onClick={() => void leave()}
          >
            {text.cancel}
          </Button>
        </form>
      ) : config ? (
        <div className="grid gap-4">
          {ways.length > 0 && (
            <div className="grid gap-1.5">
              {ways.map(({ id, name }) => (
                <Button
                  key={id}
                  variant="outline"
                  size="lg"
                  disabled={busy}
                  onClick={() => void authenticate(id)}
                >
                  {text.provider(name)}
                </Button>
              ))}
            </div>
          )}
          {config.providers.includes("password") && (
            <form
              className="grid gap-3 border-t border-border pt-4 first:border-t-0 first:pt-0"
              onSubmit={(event) => {
                event.preventDefault();
                void authenticate();
              }}
            >
              <label className={field}>
                {text.email}
                <Input
                  type="email"
                  required
                  value={email}
                  autoComplete="username"
                  onChange={(event) => setEmail(event.target.value)}
                />
              </label>
              <label className={field}>
                {text.password}
                <Input
                  type="password"
                  required
                  value={password}
                  autoComplete="current-password"
                  onChange={(event) => setPassword(event.target.value)}
                />
              </label>
              <Button type="submit" size="lg" disabled={busy}>
                {text.signIn}
              </Button>
              <div className="flex flex-wrap gap-1">
                {config.password_sign_up && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    disabled={busy || !email || !password}
                    onClick={() => void authenticate(undefined, "register")}
                  >
                    {text.register}
                  </Button>
                )}
                {message && awaitsVerification.includes(message) && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    disabled={busy || !email || !password}
                    onClick={() => void authenticate(undefined, "resend")}
                  >
                    {text.resend}
                  </Button>
                )}
              </div>
            </form>
          )}
        </div>
      ) : (
        !message && (
          <Loading>{opening ? text.opening(opening) : text.loading}</Loading>
        )
      )}
      {codeError && (
        <Notice role="alert" id="totp-error">
          {text[codeError]}
        </Notice>
      )}
      {message && <Notice role="status">{text[message]}</Notice>}
    </AuthCard>
  );
};
export default GcipSignIn;
