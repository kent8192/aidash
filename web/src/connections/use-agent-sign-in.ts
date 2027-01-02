import { useEffect, useRef, useState } from "react";
import { api } from "../api/client";
import type { AgentHarness, ExternalAgentProfile } from "../api/types";
import { desktop, desktopAvailable } from "../desktop";

type Flow =
  | { step: "idle" }
  /** The server is asked for the vendor's page, or the app waits for it. */
  | { step: "waiting" }
  /** The person agrees in the browser and brings back its last address. */
  | { step: "answering"; url: string; expires_at: string; sending: boolean };
type Notice = "failed" | "refused" | "expired";

/**
 * The address that the browser was sent back to, as the desktop app received
 * it. `null` when the app could not open the browser or listen, whatever the
 * reason: the person can still bring the address by hand.
 */
const relayed = async (
  id: string,
  harness: AgentHarness,
  url: string,
  signal: AbortSignal,
): Promise<string | null> => {
  const cancel = () =>
    void desktop.externalAgentSignInCancel(id).catch(() => {});
  signal.addEventListener("abort", cancel, { once: true });
  try {
    return await desktop.externalAgentSignInWait(id, harness, url);
  } catch {
    return null;
  } finally {
    signal.removeEventListener("abort", cancel);
  }
};

/**
 * Signs a person in to an External Agent with their own account. The vendor
 * sends the browser to a port of this computer, where only the desktop app can
 * listen; everywhere else the person pastes the address.
 */
export const useAgentSignIn = (
  tenant: string,
  harness: AgentHarness,
  /** Runs when the stored sign-in may be another one than before. */
  changed: (profile: ExternalAgentProfile) => void,
) => {
  const [flow, setFlow] = useState<Flow>({ step: "idle" });
  const [notice, setNotice] = useState<Notice | null>(null);
  const attempt = useRef<AbortController | null>(null);
  const expiry = useRef<ReturnType<typeof setTimeout>>(undefined);

  const end = (result: Notice | null) => {
    clearTimeout(expiry.current);
    attempt.current?.abort();
    attempt.current = null;
    setFlow({ step: "idle" });
    setNotice(result);
  };
  useEffect(
    () => () => {
      clearTimeout(expiry.current);
      attempt.current?.abort();
    },
    [],
  );

  const answer = async (callback_url: string, signal: AbortSignal) => {
    const profile = await api.profiles.callback(
      tenant,
      harness,
      { callback_url },
      { signal },
    );
    if (signal.aborted) return;
    end(null);
    changed(profile);
  };

  const start = async () => {
    end(null);
    const controller = new AbortController();
    const { signal } = controller;
    attempt.current = controller;
    setFlow({ step: "waiting" });
    try {
      const { authorization_url, expires_at } = await api.profiles.signIn(
        tenant,
        harness,
        { signal },
      );
      if (signal.aborted) return;
      expiry.current = setTimeout(
        () => end("expired"),
        Math.max(0, Date.parse(expires_at) - Date.now()),
      );
      const callback = desktopAvailable()
        ? await relayed(
            `${tenant}:${harness}`,
            harness,
            authorization_url,
            signal,
          )
        : null;
      if (signal.aborted) return;
      if (callback !== null) return await answer(callback, signal);
      setFlow({
        step: "answering",
        url: authorization_url,
        expires_at,
        sending: false,
      });
    } catch {
      if (!signal.aborted) end("failed");
    }
  };

  return {
    flow,
    notice,
    start,
    cancel: () => end(null),
    /** Finishes with the address of the page that the browser ended on. */
    async paste(callback_url: string) {
      const current = attempt.current;
      if (flow.step !== "answering" || !current) return;
      setNotice(null);
      setFlow({ ...flow, sending: true });
      try {
        await answer(callback_url, current.signal);
      } catch {
        if (current.signal.aborted) return;
        setNotice("refused");
        setFlow({ ...flow, sending: false });
      }
    },
  };
};
