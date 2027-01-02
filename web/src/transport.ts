import en from "./locales/en-US.json";
import ja from "./locales/ja-JP.json";
import { desktop, desktopAvailable, type ConnectionProfile } from "./desktop";
import { storedLocale } from "./locale";
export const AUTHENTICATION_EXPIRED = "aidash:unauthorized";
let generation = 0;
let activeConnection: ConnectionProfile | null = null;
let lifetime = new AbortController();
let readRetryAt = 0;

/**
 * Ends every request in flight, including response bodies still being read.
 * Whatever they return belongs to the identity or server that was left.
 */
export const endRequests = (): void => {
  generation += 1;
  readRetryAt = 0;
  lifetime.abort();
  lifetime = new AbortController();
};
export const selectConnection = (profile: ConnectionProfile | null): void => {
  activeConnection = profile;
  endRequests();
};
/** Names the server this window works with, for what it stores per server. */
export const connectionOrigin = (): string => {
  return desktopAvailable()
    ? (activeConnection?.origin ?? "")
    : window.location.origin;
};
const csrfToken = (): string | null => {
  return (
    document.cookie
      .split(";")
      .map((part) => part.trim())
      .find((part) => part.startsWith("aidash-csrf="))
      ?.slice("aidash-csrf=".length) ?? null
  );
};
export class ApiError extends Error {
  readonly status: number;
  /** False when no response arrived, so the server's outcome is unknown. */
  readonly responseReceived: boolean;
  /** Seconds until the server accepts the request again. */
  readonly retryAfter?: number;
  /** The error body, such as the current version after a conflict. */
  readonly detail: Record<string, unknown>;
  constructor(
    message: string,
    status: number,
    options: {
      responseReceived?: boolean;
      retryAfter?: number;
      detail?: Record<string, unknown>;
    } = {},
  ) {
    super(message);
    this.status = status;
    this.responseReceived = options.responseReceived ?? false;
    this.retryAfter = options.retryAfter;
    this.detail = options.detail ?? {};
  }
}
const current = (expected: number): void => {
  if (expected !== generation)
    throw new ApiError("Connection or identity changed", 409);
};
/** Raw HTTP for callers that handle every status themselves. */
export const sessionFetch = async (
  path: string,
  options: RequestInit = {},
): Promise<Response> => {
  const expected = generation;
  if (!path.startsWith("/") || path.startsWith("//") || /[\\\r\n]/.test(path))
    throw new ApiError("Invalid API path", 400);
  const base = connectionOrigin();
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
      current(expected);
      if (access) headers.set("authorization", `Bearer ${access.access_token}`);
      else headers.delete("authorization");
    }
    current(expected);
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
    current(expected);
    // Only retry an explicit authentication rejection; never replay a mutation
    // after a transport failure with an unknown server outcome.
    if (native && response.status === 401 && headers.has("authorization")) {
      await response.body?.cancel();
      response = await send(true);
      current(expected);
    }
    // Keep the fence through body consumption, including long downloads.
    const bodyless =
      [204, 205, 304].includes(response.status) ||
      options.method?.toUpperCase() === "HEAD";
    if (bodyless) await response.body?.cancel();
    const reader = bodyless ? undefined : response.body?.getReader();
    const body = reader
      ? new ReadableStream<Uint8Array>({
          async pull(stream) {
            try {
              current(expected);
              const chunk = await reader.read();
              current(expected);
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
};
const rateLimitDelay = (response: Response): number => {
  const header = response.headers.get("retry-after");
  if (header === null) return 1000;
  if (/^\d+$/.test(header)) {
    const seconds = Number(header);
    return Number.isFinite(seconds * 1000) ? 1000 * seconds : 1000;
  }
  const date = Date.parse(header);
  return Number.isFinite(date) ? Math.max(0, date - Date.now()) : 1000;
};

/** Every polled read shares the cooldown a 429 asks for. */
const pacedRead = async (
  path: string,
  options: RequestInit,
): Promise<Response> => {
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
};

const errorMessage = (data: unknown, fallback: string): string => {
  const error = (data as { error?: unknown } | null)?.error;
  if (typeof error === "string") return error;
  const message = (error as { message?: unknown } | undefined)?.message;
  return typeof message === "string" ? message : fallback;
};

/** Resolves with a successful response and throws `ApiError` for any other. */
export const authenticatedFetch = async (
  url: string,
  options: RequestInit = {},
): Promise<Response> => {
  const response =
    url.startsWith("/api/") && (options.method ?? "GET").toUpperCase() === "GET"
      ? await pacedRead(url, options)
      : await sessionFetch(url, options);
  if (response.ok) return response;
  const expected = generation;
  const data: unknown = await response.json().catch(() => null);
  current(expected);
  const messages = storedLocale() === "en-US" ? en : ja;
  if (response.status === 401)
    window.dispatchEvent(new Event(AUTHENTICATION_EXPIRED));
  const message =
    response.status === 401
      ? messages.credentialInvalid
      : response.status === 403
        ? messages.accessDenied
        : errorMessage(data, response.statusText || `HTTP ${response.status}`);
  throw new ApiError(message, response.status, {
    responseReceived: true,
    retryAfter:
      response.status === 429 ? rateLimitDelay(response) / 1000 : undefined,
    detail:
      data && typeof data === "object" && !Array.isArray(data)
        ? (data as Record<string, unknown>)
        : undefined,
  });
};
export const apiFetch = async <T>(
  url: string,
  options: RequestInit = {},
): Promise<T> => {
  const expected = generation;
  const response = await authenticatedFetch(url, options);
  // A bodyless success, such as the 204 of a delete, has nothing to parse, but
  // it still resolves only for the connection it was sent to.
  if ([204, 205].includes(response.status)) {
    current(expected);
    return undefined as T;
  }
  const result = (await response.json()) as T;
  current(expected);
  return result;
};
/** Starts sign-in; the browser leaves the page and returns to `returnTo`. */
export const signIn = async (returnTo: string): Promise<void> => {
  if (desktopAvailable()) {
    await desktop.login();
    return;
  }
  const response = await sessionFetch("/auth/oidc/start", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ return_to: returnTo }),
  });
  if (!response.ok) throw new ApiError("Sign-in failed", response.status);
  const { authorization_url } = (await response.json()) as {
    authorization_url: string;
  };
  window.location.assign(authorization_url);
};
export const signOut = async (allDevices: boolean): Promise<void> => {
  if (allDevices || !desktopAvailable()) {
    const response = await sessionFetch(
      allDevices ? "/auth/logout-all" : "/auth/logout",
      { method: "POST" },
    );
    if (!response.ok) throw new ApiError("Logout failed", response.status);
  }
  // The desktop app also keeps a credential of its own.
  if (desktopAvailable()) await desktop.logout();
};
