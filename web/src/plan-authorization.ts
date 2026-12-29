import type {
  PlanAuthorizationCompleted,
  PlanAuthorizationStarted,
  PlanConnectionApi,
} from "./plan-connection-api";

const POLL_MS = 2_000;
const LIFETIME_MS = 15 * 60_000;

export function watchAuthorization(
  api: Pick<PlanConnectionApi, "complete" | "received">,
  workspace: string,
  started: PlanAuthorizationStarted,
  signal: AbortSignal,
  ui: {
    current(): boolean;
    busy(value: boolean): void;
    completed(result: PlanAuthorizationCompleted): void;
    failed(): void;
    conflict(): void;
    expired(): void;
  },
) {
  const attempt_id = started.attempt_id;
  const deadline = Math.min(
    Date.now() + LIFETIME_MS,
    Date.parse(started.expires_at),
  );
  const lifetime = new AbortController();
  let timer: ReturnType<typeof setTimeout>;
  let running = false;
  let reconcile = false;
  let paste: string | undefined;
  let receipt: string | undefined;
  const stop = () => {
    clearTimeout(timer);
    clearTimeout(expiration);
    lifetime.abort();
    signal.removeEventListener("abort", stop);
  };
  const expire = () => {
    stop();
    if (ui.current()) ui.expired();
  };
  const expiration = setTimeout(expire, Math.max(0, deadline - Date.now()));
  signal.addEventListener("abort", stop, { once: true });
  const active = () => !lifetime.signal.aborted && ui.current();

  // A paste during a read waits for it. An ambiguous write must first
  // establish that this exact attempt still exists with a receipt-free poll.
  async function run() {
    if (!active() || running) return;
    clearTimeout(timer);
    if (Date.now() >= deadline) return expire();
    running = true;
    const callback = reconcile ? undefined : paste;
    const proof = reconcile || callback ? undefined : receipt;
    const consuming = !!(callback || proof);
    if (callback) paste = undefined;
    if (consuming) ui.busy(true);
    const options = { signal: lifetime.signal };
    try {
      const result = callback
        ? await api.complete(
            workspace,
            { callback_url: callback, attempt_id },
            options,
          )
        : (
            await api.received(
              workspace,
              { attempt_id, receipt: proof },
              options,
            )
          ).completed;
      if (!active()) return;
      if (result) {
        stop();
        ui.completed(result);
        return;
      }
      reconcile = false;
    } catch (error) {
      if (!active()) return;
      const status =
        error instanceof Error && "status" in error ? Number(error.status) : 0;
      if (status === 409) {
        stop();
        ui.conflict();
        return;
      }
      if (!status || status === 408 || status === 429 || status >= 500) {
        if (consuming) {
          reconcile = true;
          if (callback) paste = callback;
        }
      } else if (callback) {
        ui.failed();
      } else {
        stop();
        ui.conflict();
        return;
      }
    } finally {
      running = false;
      if (active()) {
        ui.busy(!!paste);
        if (paste && !reconcile) void run();
        else if (started.listening || reconcile)
          timer = setTimeout(run, POLL_MS);
      }
    }
  }
  if (started.listening) timer = setTimeout(run, POLL_MS);
  return {
    paste(url: string) {
      if (!active() || !url) return;
      paste = url;
      ui.busy(true);
      void run();
    },
    receive(value: string) {
      if (active()) receipt = value;
    },
  };
}
