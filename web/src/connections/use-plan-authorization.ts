import { useEffect, useRef, useState } from "react";
import { planConnectionApi } from "@slots/plan-connections";
import { desktop, desktopAvailable } from "../desktop";
import { watchAuthorization } from "../plan-authorization";
import type {
  PlanAuthorizationCompleted,
  PlanAuthorizationStarted,
} from "../plan-connection-api";

type PlanFlow =
  | { step: "idle" }
  /** The desktop app opened the browser, or the server has no link yet. */
  | { step: "waiting" }
  /** The person consents in another tab. */
  | {
      step: "authorizing";
      url: string;
      /** Whether the server itself receives the browser's answer. */
      listening: boolean;
      popupBlocked: boolean;
      completing: boolean;
    };
type PlanNotice =
  | "connected"
  | "denied"
  | "usage_not_granted"
  | "incomplete"
  | "not_started"
  | "ended"
  | "expired";

/** One try at connecting. Aborting it ends every part of it. */
type Attempt = {
  controller: AbortController;
  popup: Window | null;
  watch: ReturnType<typeof watchAuthorization> | null;
};

const outcomes: Record<PlanAuthorizationCompleted["outcome"], PlanNotice> = {
  connected: "connected",
  reconnected: "connected",
  denied: "denied",
  plan_usage_not_granted: "usage_not_granted",
  failed: "incomplete",
};

/** Whether `event` is the receipt that the page of `started` posts back. */
function receiptOf(
  event: MessageEvent,
  popup: Window | null,
  started: PlanAuthorizationStarted,
): string | null {
  const { data } = event;
  return popup &&
    event.source === popup &&
    event.origin === new URL(started.redirect_uri).origin &&
    data?.type === "aidash.plan" &&
    data.attempt_id === started.attempt_id &&
    typeof data.receipt === "string" &&
    /^[a-f0-9]{64}$/.test(data.receipt)
    ? data.receipt
    : null;
}

/**
 * Signs a person in to their ChatGPT Plan. `changed` runs whenever the stored
 * connection may be another one than before.
 */
export function usePlanAuthorization(workspace: string, changed: () => void) {
  const [flow, setFlow] = useState<PlanFlow>({ step: "idle" });
  const [notice, setNotice] = useState<PlanNotice | null>(null);
  const attempt = useRef<Attempt | null>(null);

  const end = (result: PlanNotice | null) => {
    attempt.current?.controller.abort();
    attempt.current = null;
    setFlow({ step: "idle" });
    setNotice(result);
  };
  useEffect(() => () => attempt.current?.controller.abort(), []);

  const connect = async () => {
    end(null);
    const controller = new AbortController();
    const { signal } = controller;
    const current: Attempt = { controller, popup: null, watch: null };
    attempt.current = current;
    setFlow({ step: "waiting" });
    const completed = (result: PlanAuthorizationCompleted) => {
      end(outcomes[result.outcome]);
      changed();
    };
    let failure: PlanNotice = "not_started";
    try {
      if (desktopAvailable()) {
        const listener = await desktop.planListen();
        const cancel = () =>
          void desktop.planCancel(listener.id).catch(() => {});
        if (signal.aborted) return cancel();
        signal.addEventListener("abort", cancel, { once: true });
        const started = await planConnectionApi.start(
          workspace,
          { port: listener.port },
          { signal },
        );
        failure = "incomplete";
        const callback_url = await desktop.planWait(
          listener.id,
          started.authorization_url,
        );
        signal.removeEventListener("abort", cancel);
        const result = await planConnectionApi.complete(
          workspace,
          { callback_url },
          { signal },
        );
        if (!signal.aborted) completed(result);
        return;
      }
      const started = await planConnectionApi.start(workspace, {}, { signal });
      if (signal.aborted) return;
      setFlow({
        step: "authorizing",
        url: started.authorization_url,
        listening: started.listening,
        popupBlocked: false,
        completing: false,
      });
      const watch = watchAuthorization(
        planConnectionApi,
        workspace,
        started,
        signal,
        {
          current: () => !signal.aborted,
          busy: (completing) =>
            setFlow((shown) =>
              shown.step === "authorizing" ? { ...shown, completing } : shown,
            ),
          completed,
          failed: () => setNotice("incomplete"),
          conflict() {
            end("ended");
            changed();
          },
          expired: () => end("expired"),
        },
      );
      current.watch = watch;
      if (started.listening)
        window.addEventListener(
          "message",
          (event) => {
            const receipt = receiptOf(event, current.popup, started);
            if (receipt) watch.receive(receipt);
          },
          { signal },
        );
    } catch {
      if (!signal.aborted) end(failure);
    }
  };

  return {
    flow,
    notice,
    connect,
    cancel: () => end(null),
    /** Opens the consent page so that it can answer; false leaves the link. */
    openWindow(): boolean {
      if (flow.step !== "authorizing" || !flow.listening || !attempt.current)
        return false;
      const popup = window.open(flow.url, "_blank");
      attempt.current.popup = popup;
      if (!popup) setFlow({ ...flow, popupBlocked: true });
      return popup !== null;
    },
    /** Completes with the address of the page the browser ended on. */
    paste(url: string) {
      setNotice(null);
      attempt.current?.watch?.paste(url);
    },
  };
}
