import en from "./locales/en-US.json";
import ja from "./locales/ja-JP.json";
import { desktop, desktopAvailable, type ConnectionProfile } from "./desktop";
export const AUTHENTICATION_EXPIRED = "aidash:unauthorized";
export const CONNECTION_CHANGED = "aidash:connection-changed";
/** Dispatched after a change the browser session's Mappings show, such as a
 *  Tenant label or a deleted Tenant, so every context selector reads the
 *  session again. */
export const SESSION_CHANGED = "aidash:session-changed";
const CONTEXT_KEY = "aidash-context";
let contextGeneration = 0;
let activeConnection: ConnectionProfile | null = null;
let lifetime = new AbortController();
let readRetryAt = 0;

/** The context selector for a Mapping names its Tenant, so the server looks
 * the Mapping up within that Tenant only (ADR 0047). A header carries only
 * visible ASCII, so the Tenant name is percent-encoded as the server encodes
 * it: every UTF-8 byte outside visible ASCII, and `%`, becomes `%XX`. */
export function mappingContext(mapping: {
  tenant: string;
  id: string;
}): string {
  let tenant = "";
  for (const byte of new TextEncoder().encode(mapping.tenant))
    tenant +=
      byte > 0x20 && byte < 0x7f && byte !== 0x25
        ? String.fromCharCode(byte)
        : `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
  return `mapping:${tenant}:${mapping.id}`;
}
export function dashboardContext(): string | null {
  return sessionStorage.getItem(CONTEXT_KEY);
}
function invalidate(): void {
  contextGeneration += 1;
  readRetryAt = 0;
  lifetime.abort();
  lifetime = new AbortController();
}
export function selectDashboardContext(value: string | null): void {
  invalidate();
  if (value) sessionStorage.setItem(CONTEXT_KEY, value);
  else sessionStorage.removeItem(CONTEXT_KEY);
}
export function selectConnection(profile: ConnectionProfile | null): void {
  activeConnection = profile;
  selectDashboardContext(null);
  sessionStorage.removeItem("aidash-session-id");
  window.dispatchEvent(new Event(CONNECTION_CHANGED));
}
export function transportGeneration(): number {
  return contextGeneration;
}
export function csrfToken(): string | null {
  return (
    document.cookie
      .split(";")
      .map((part) => part.trim())
      .find((part) => part.startsWith("aidash-csrf="))
      ?.slice("aidash-csrf=".length) ?? null
  );
}
export class ApiError extends Error {
  status: number;
  readonly responseReceived: boolean;
  /** The message says which of a Run's reads keeps it from this reader. */
  readonly runReads: boolean;
  /** Seconds until a refused Authority Change can be sent again. */
  readonly retryAfter?: number;
  /** The error envelope's other fields, such as a machine-readable `code`. */
  readonly detail?: Record<string, unknown>;
  constructor(
    message: string,
    status: number,
    responseReceived = false,
    runReads = false,
    retryAfter?: number,
    detail?: Record<string, unknown>,
  ) {
    super(message);
    this.status = status;
    this.responseReceived = responseReceived;
    this.runReads = runReads;
    this.retryAfter = retryAfter;
    this.detail = detail;
  }
}
/** What a refused read or resume of a Run says: what it read, or what it uses. */
type RunReadsBlock =
  | {
      kind: "definition_not_approved";
      definition?: { id: string; version: string };
    }
  | { kind: "definition_not_readable" }
  | { kind: "definition_not_usable" }
  | { kind: "remote_read" }
  | { kind: "semantic_read" }
  | { kind: "source"; source: string }
  | { kind: "source_changed" };
function runReadsMessage(block: RunReadsBlock, messages: typeof en): string {
  switch (block.kind) {
    case "definition_not_approved":
      return block.definition
        ? messages.runReadsDefinitionNamed.replace(
            "{definition}",
            `${block.definition.id}@${block.definition.version}`,
          )
        : messages.runReadsDefinition;
    case "definition_not_readable":
      return messages.runReadsNotReadable;
    case "definition_not_usable":
      return messages.runReadsNotUsable;
    case "remote_read":
      return messages.runReadsRemote;
    case "semantic_read":
      return messages.runReadsSemantic;
    case "source":
      return messages.runReadsSource.replace("{source}", block.source);
    case "source_changed":
      return messages.runReadsSourceChanged;
  }
}
/** The wait a Policy Busy refusal asks for, or `undefined` for any other response. */
export async function policyBusyWait(
  response: Response,
): Promise<number | undefined> {
  if (response.status !== 503) return undefined;
  const body = (await response
    .clone()
    .json()
    .catch(() => ({}))) as { error?: unknown };
  if (body.error !== "POLICY_BUSY") return undefined;
  return Number(response.headers.get("retry-after")) || 1;
}
function current(generation: number): void {
  if (generation !== contextGeneration)
    throw new ApiError("Connection or authority changed", 409);
}
/** Raw HTTP for session lifecycle calls, whose callers handle 401 themselves. */
export async function sessionFetch(
  path: string,
  options: RequestInit = {},
): Promise<Response> {
  const generation = contextGeneration;
  const connection = activeConnection;
  if (!path.startsWith("/") || path.startsWith("//") || /[\\\r\n]/.test(path))
    throw new ApiError("Invalid API path", 400);
  const base = desktopAvailable() ? connection?.origin : window.location.origin;
  if (!base) throw new ApiError("Choose an Aidash connection", 400);
  const url = new URL(path, base);
  if (
    url.origin !== new URL(base).origin ||
    !/^\/(api|auth)(\/|$)/.test(url.pathname)
  )
    throw new ApiError("Invalid API destination", 400);
  const controller = new AbortController();
  const parent = lifetime.signal;
  const abort = () => controller.abort();
  parent.addEventListener("abort", abort, { once: true });
  options.signal?.addEventListener("abort", abort, { once: true });
  if (parent.aborted || options.signal?.aborted) abort();
  const headers = new Headers(options.headers);
  // A caller naming a context, such as a deleted Tenant's Mapping to
  // restore it, keeps it; every other request carries the chosen one.
  const context = dashboardContext();
  if (context && !headers.has("x-aidash-context"))
    headers.set("x-aidash-context", context);
  const native = desktopAvailable();
  if (native) {
    headers.delete("x-aidash-csrf");
    headers.delete("authorization");
  } else if (
    !["GET", "HEAD", "OPTIONS"].includes(
      (options.method ?? "GET").toUpperCase(),
    )
  ) {
    const csrf = csrfToken();
    if (csrf) headers.set("x-aidash-csrf", csrf);
  }
  const cleanup = () => {
    parent.removeEventListener("abort", abort);
    options.signal?.removeEventListener("abort", abort);
  };
  const send = async (force: boolean) => {
    if (native) {
      const access = await desktop.access(
        force ? headers.get("authorization")?.slice(7) : undefined,
      );
      current(generation);
      if (access) headers.set("authorization", `Bearer ${access.access_token}`);
      else headers.delete("authorization");
    }
    current(generation);
    return fetch(native ? url.toString() : path, {
      ...options,
      headers,
      signal: controller.signal,
      credentials: native ? "omit" : "same-origin",
      redirect: "error",
    });
  };
  try {
    let response = await send(false);
    current(generation);
    // Only retry an explicit authentication rejection; never replay a mutation
    // after a transport failure with an unknown server outcome.
    if (native && response.status === 401 && headers.has("authorization")) {
      await response.body?.cancel();
      response = await send(true);
      current(generation);
    }
    // Keep the generation fence through body consumption, including streamed SSE.
    const bodyless =
      [204, 205, 304].includes(response.status) ||
      options.method?.toUpperCase() === "HEAD";
    if (bodyless) await response.body?.cancel();
    const reader = bodyless ? undefined : response.body?.getReader();
    const body = reader
      ? new ReadableStream<Uint8Array>({
          async pull(stream) {
            try {
              current(generation);
              const chunk = await reader.read();
              current(generation);
              if (controller.signal.aborted)
                throw new DOMException("Aborted", "AbortError");
              if (chunk.done) {
                cleanup();
                reader.releaseLock();
                stream.close();
              } else stream.enqueue(chunk.value);
            } catch (error) {
              cleanup();
              await reader.cancel().catch(() => {});
              stream.error(error);
            }
          },
          async cancel() {
            cleanup();
            await reader.cancel().catch(() => {});
          },
        })
      : null;
    if (!reader) cleanup();
    return new Response(body, {
      status: response.status,
      statusText: response.statusText,
      headers: response.headers,
    });
  } catch (error) {
    cleanup();
    throw error;
  }
}
/** Whether the session itself is still valid; it ignores the context. */
async function sessionHolds(): Promise<boolean> {
  const response = await sessionFetch("/auth/session", {
    cache: "no-store",
  }).catch(() => null);
  await response?.body?.cancel();
  return response?.ok === true;
}
function rateLimitDelay(response: Response): number {
  const header = response.headers.get("retry-after");
  if (header === null) return 1000;
  if (/^\d+$/.test(header)) {
    const seconds = Number(header);
    return Number.isFinite(seconds * 1000) ? 1000 * seconds : 1000;
  }
  const date = Date.parse(header);
  return Number.isFinite(date) ? Math.max(0, date - Date.now()) : 1000;
}

/** Thread, Graph View and approval reads share the local cooldown. */
async function dashboardRead(
  path: string,
  options: RequestInit,
): Promise<Response> {
  const connection = lifetime.signal;
  const request = options.signal;
  const assertActive = () => {
    if (connection.aborted || request?.aborted)
      throw new DOMException("Aborted", "AbortError");
  };
  const wait = async () => {
    while (readRetryAt > Date.now()) {
      // Spread requests from separate views that receive the same server deadline.
      const delay = Math.min(
        readRetryAt - Date.now() + Math.random() * 250,
        60_000,
      );
      await new Promise<void>((resolve, reject) => {
        assertActive();
        const cleanup = () => {
          connection.removeEventListener("abort", abort);
          request?.removeEventListener("abort", abort);
        };
        const abort = () => {
          clearTimeout(timer);
          cleanup();
          reject(new DOMException("Aborted", "AbortError"));
        };
        const timer = setTimeout(() => {
          cleanup();
          resolve();
        }, delay);
        connection.addEventListener("abort", abort, { once: true });
        request?.addEventListener("abort", abort, { once: true });
      });
    }
  };
  for (let attempt = 0; ; attempt++) {
    await wait();
    assertActive();
    const response = await sessionFetch(path, options);
    if (connection.aborted || request?.aborted) {
      await response.body?.cancel();
      assertActive();
    }
    if (response.status !== 429) return response;
    readRetryAt = Math.max(readRetryAt, Date.now() + rateLimitDelay(response));
    if (attempt > 0) return response;
    await response.body?.cancel();
  }
}

export async function authenticatedFetch(
  url: string,
  options: RequestInit = {},
): Promise<Response> {
  const response =
    url.startsWith("/api/") && (options.method ?? "GET").toUpperCase() === "GET"
      ? await dashboardRead(url, options)
      : await sessionFetch(url, options);
  if (!response.ok) {
    const generation = contextGeneration;
    const data = await response
      .json()
      .catch(() => ({ error: response.statusText }));
    current(generation);
    const messages =
      localStorage.getItem("aidash-locale") === "en-US" ? en : ja;
    if (response.status === 401) {
      // A desktop token sees a deleted Tenant as unknown (ADR 0060). While
      // its session still holds, refresh the contexts instead of signing out.
      if (desktopAvailable() && dashboardContext() && (await sessionHolds())) {
        current(generation);
        window.dispatchEvent(new Event(SESSION_CHANGED));
        throw new ApiError(
          typeof data.error === "string" ? data.error : response.statusText,
          response.status,
          true,
        );
      }
      window.dispatchEvent(
        new CustomEvent(AUTHENTICATION_EXPIRED, {
          detail: messages.credentialInvalid,
        }),
      );
      throw new ApiError(messages.credentialInvalid, response.status, true);
    }
    if (data.run_reads)
      throw new ApiError(
        runReadsMessage(data.run_reads, messages),
        response.status,
        true,
        true,
      );
    if (response.status === 403)
      throw new ApiError(
        messages.accessDenied,
        response.status,
        true,
        false,
        undefined,
        data && typeof data === "object" ? data : undefined,
      );
    if (response.status === 503 && data.error === "POLICY_BUSY")
      throw new ApiError(
        messages.policyBusy,
        response.status,
        true,
        false,
        Number(response.headers.get("retry-after")) || 1,
      );
    // The chosen Tenant was deleted; the session no longer offers it.
    if (response.status === 410)
      window.dispatchEvent(new Event(SESSION_CHANGED));
    throw new ApiError(
      typeof data.error === "string"
        ? data.error
        : (data.error?.message ?? response.statusText),
      response.status,
      true,
      false,
      response.status === 429 ? rateLimitDelay(response) / 1000 : undefined,
      data && typeof data === "object" ? data : undefined,
    );
  }
  return response;
}
export async function apiFetch<T>(
  url: string,
  options: RequestInit = {},
): Promise<T> {
  const generation = contextGeneration;
  const response = await authenticatedFetch(url, options);
  if (response.headers.get("content-type")?.startsWith("text/event-stream"))
    return response as T;
  // A bodyless success, such as the 204 of a delete, has nothing to parse, but
  // it still resolves under the connection and Mapping it was sent for.
  if ([204, 205].includes(response.status)) {
    current(generation);
    return undefined as T;
  }
  const result = (await response.json()) as T;
  current(generation);
  return result;
}
export async function signIn(returnTo: string): Promise<void> {
  if (desktopAvailable()) await desktop.login();
  else
    window.location.assign(
      `/auth/login?return_to=${encodeURIComponent(returnTo)}`,
    );
}
export async function signOut(allDevices: boolean): Promise<void> {
  if (desktopAvailable() && !allDevices) {
    await desktop.logout();
    return;
  }
  const response = await sessionFetch(
    allDevices ? "/auth/logout-all" : "/auth/logout",
    { method: "POST" },
  );
  if (!response.ok) throw new Error("Logout failed");
  if (desktopAvailable()) await desktop.logout();
}
