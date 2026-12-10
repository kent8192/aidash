import { useEffect, useState } from "react";
import { humanAnswer } from "../generated/aidash";
import type { HumanRequest } from "../types";
import type { Submit } from "../forms";
import { ApiError, apiFetch } from "../transport";
import { desktop, desktopAvailable } from "../desktop";
import { Badge, Field, useI18n } from "../ui";
import { Alert, Hint, Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import {
  countdown,
  errorCode,
  externalAgentSignInErrorKey,
  parseExternalAgentSignIn,
  secondsLeft,
  type ExternalAgentSignInChallenge,
} from "./external-agent-sign-in-model";

/**
 * Thread card for `EXTERNAL_AGENT_SIGN_IN` (ADR 0187): the requester signs in
 * using their own real browser (RFC 8252) and relays only the single-use PKCE
 * loopback callback back to the isolated sign-in Pod.
 */
export function ExternalAgentSignIn({
  request,
  submit,
}: {
  request: HumanRequest;
  submit: Submit;
}) {
  const { t } = useI18n();
  const prompt = parseExternalAgentSignIn(request.prompt);
  const [now, setNow] = useState(() => Date.now());
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [challenge, setChallenge] =
    useState<ExternalAgentSignInChallenge | null>(null);
  const [manualCallback, setManualCallback] = useState(false);
  const [submitted, setSubmitted] = useState(false);
  const [declined, setDeclined] = useState(false);
  const finished = request.response !== null;

  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => {
      window.clearInterval(timer);
      if (desktopAvailable()) {
        void desktop.externalAgentSignInCancel(request.id).catch(() => {});
      }
    };
  }, [request.id]);

  const left = secondsLeft(request.created_at, now);
  const expired = !finished && left === 0;

  const deliverCallback = async (callbackUrl: string) => {
    setBusy(true);
    setError("");
    try {
      await apiFetch<{ accepted: boolean }>(
        `/api/human-requests/${encodeURIComponent(request.id)}/external-agent-sign-in/callback`,
        {
          method: "POST",
          body: JSON.stringify({ callback_url: callbackUrl }),
        },
      );
      setSubmitted(true);
      setManualCallback(false);
    } catch (reason) {
      const status = reason instanceof ApiError ? reason.status : undefined;
      const code =
        reason instanceof ApiError
          ? (errorCode(reason.detail) ?? reason.message)
          : undefined;
      setError(t(externalAgentSignInErrorKey(status, code)));
    } finally {
      setBusy(false);
    }
  };

  const start = async () => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      const fetched = await apiFetch<ExternalAgentSignInChallenge>(
        `/api/human-requests/${encodeURIComponent(request.id)}/external-agent-sign-in`,
        { method: "GET" },
      );
      setChallenge(fetched);
      if (desktopAvailable()) {
        try {
          const callbackUrl = await desktop.externalAgentSignInWait(
            request.id,
            fetched.harness,
            fetched.authorization_url,
          );
          await deliverCallback(callbackUrl);
          return;
        } catch (relayError) {
          const message =
            relayError instanceof Error
              ? relayError.message
              : String(relayError ?? "");
          if (message.includes("PORT_IN_USE")) {
            setManualCallback(true);
            setBusy(false);
            return;
          }
          setError(t("externalAgentSignInFailed"));
          setBusy(false);
          return;
        }
      }
      setManualCallback(true);
      setBusy(false);
    } catch (reason) {
      const status = reason instanceof ApiError ? reason.status : undefined;
      const code =
        reason instanceof ApiError
          ? (errorCode(reason.detail) ?? reason.message)
          : undefined;
      setError(t(externalAgentSignInErrorKey(status, code)));
      setBusy(false);
    }
  };

  const cancel = async () => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      if (desktopAvailable()) {
        void desktop.externalAgentSignInCancel(request.id).catch(() => {});
      }
      if (await submit(() => humanAnswer(request.id, { done: false }))) {
        setDeclined(true);
      }
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="grid min-w-0 justify-items-start gap-3">
      <Badge value={request.kind} />
      <p className="whitespace-pre-wrap text-[13px] leading-relaxed text-foreground [overflow-wrap:anywhere]">
        {prompt?.reason ?? t("externalAgentSignInNoReason")}
      </p>
      {finished || declined ? (
        <Notice role="status">{t("externalAgentSignInFinished")}</Notice>
      ) : expired ? (
        <Notice role="status" tone="warning">
          {t("externalAgentSignInExpired")}
        </Notice>
      ) : submitted ? (
        <Notice role="status">{t("externalAgentSignInCompleting")}</Notice>
      ) : (
        <>
          <Hint>
            {t("handoverRemaining").replace("{time}", countdown(left))}
          </Hint>
          {!manualCallback && (
            <div className="flex flex-wrap gap-2">
              <Button
                type="button"
                disabled={busy}
                onClick={() => void start()}
              >
                {t("externalAgentSignInStart")}
              </Button>
              <Button
                type="button"
                variant="outline"
                disabled={busy}
                onClick={() => void cancel()}
              >
                {t("cancel")}
              </Button>
            </div>
          )}
          {manualCallback && challenge && (
            <div className="grid w-full gap-3">
              <a
                className="text-brand underline"
                href={challenge.authorization_url}
                target="_blank"
                rel="noopener noreferrer"
              >
                {t("externalAgentSignInOpenBrowser")}
              </a>
              <Hint>
                {t("externalAgentSignInPasteHint").replace(
                  "{host}",
                  `${challenge.callback_host}:${challenge.callback_port}`,
                )}
              </Hint>
              <form
                className="grid gap-3"
                onSubmit={(event) => {
                  event.preventDefault();
                  const form = event.currentTarget;
                  const callbackUrl = String(
                    new FormData(form).get("callback_url") ?? "",
                  ).trim();
                  form.reset();
                  if (callbackUrl) void deliverCallback(callbackUrl);
                }}
              >
                <Field label={t("externalAgentSignInCallbackLabel")}>
                  <Input
                    name="callback_url"
                    type="password"
                    autoComplete="off"
                    required
                    maxLength={8192}
                    spellCheck={false}
                    disabled={busy}
                  />
                </Field>
                <div className="flex flex-wrap gap-2">
                  <Button type="submit" disabled={busy}>
                    {t("externalAgentSignInSubmitCallback")}
                  </Button>
                  <Button
                    type="button"
                    variant="outline"
                    disabled={busy}
                    onClick={() => void cancel()}
                  >
                    {t("cancel")}
                  </Button>
                </div>
              </form>
            </div>
          )}
        </>
      )}
      {error && <Alert>{error}</Alert>}
    </div>
  );
}
