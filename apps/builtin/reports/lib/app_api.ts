/**
 * Typed Aidash App API (GraphQL) client for Deno Tenant Apps.
 *
 * Handles `x-aidash-viewer-token` forwarding, token redaction in error
 * messages, GraphQL error-code to HTTP status mapping, and paginated queries.
 */

export const DEFAULT_API_URL = "http://api.aidash.internal/";
export const VIEWER_TOKEN_HEADER = "x-aidash-viewer-token";

interface GraphQLErrorItem {
  message?: string;
  extensions?: { code?: string; details?: unknown };
}

interface GraphQLPayload<T> {
  data?: T;
  errors?: GraphQLErrorItem[];
}

export class AppApiError extends Error {
  readonly code: string;
  readonly status: number;
  /** What the App API adds to a refusal, such as the Rules a Record breaks. */
  readonly details?: unknown;

  constructor(
    message: string,
    code = "UPSTREAM",
    status = 502,
    details?: unknown,
  ) {
    super(message);
    this.name = "AppApiError";
    this.code = code;
    this.status = status;
    this.details = details;
  }
}

export function resolveDefaultApiUrl(): string {
  try {
    const fromEnv = Deno.env.get("AIDASH_API_URL")?.trim();
    if (fromEnv) return normalizeBaseUrl(fromEnv);
  } catch {
    // `--allow-env` may be omitted inside hardened App Pods.
  }
  return DEFAULT_API_URL;
}

export function normalizeBaseUrl(rawUrl: string): string {
  return rawUrl.endsWith("/") ? rawUrl : `${rawUrl}/`;
}

export function extractViewerToken(request: Request): string | null {
  const token = request.headers.get(VIEWER_TOKEN_HEADER)?.trim() ?? "";
  return token.length > 0 ? token : null;
}

export function sanitizeMessage(message: string, viewerToken: string): string {
  if (!viewerToken) return message;
  return message.split(viewerToken).join("[redacted]");
}

export function statusForErrorCode(code: string): number {
  switch (code) {
    case "UNAUTHORIZED":
      return 401;
    case "FORBIDDEN":
      return 403;
    case "REFUSED":
    case "BUDGET_EXHAUSTED":
      return 402;
    case "NOT_FOUND":
      return 404;
    case "CONFLICT":
    case "VERSION_CONFLICT":
      return 409;
    case "INVALID":
    case "UNPROCESSABLE":
    case "RULE_VIOLATION":
    case "DUPLICATE_KEY":
    case "BROKEN_REFERENCE":
    case "QUOTA_EXCEEDED":
      return 422;
    case "UNAVAILABLE":
      return 503;
    case "INTERNAL":
    default:
      return 502;
  }
}

export interface AppApiClientOptions {
  apiUrl?: string;
  fetch?: typeof globalThis.fetch;
}

export interface PageResult<T> {
  items: readonly T[];
  total: number;
}

export class AppApiClient {
  readonly #apiUrl: string;
  readonly #fetch: typeof globalThis.fetch;

  constructor(options: AppApiClientOptions = {}) {
    this.#apiUrl = normalizeBaseUrl(options.apiUrl ?? resolveDefaultApiUrl());
    this.#fetch = options.fetch ?? globalThis.fetch;
  }

  async graphql<T>(
    viewerToken: string,
    query: string,
    variables: Record<string, unknown> = {},
  ): Promise<T> {
    let response: Response;
    try {
      response = await this.#fetch(`${this.#apiUrl}api/app`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${viewerToken}`,
        },
        body: JSON.stringify({ query, variables }),
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      throw new AppApiError(
        `App API unreachable: ${sanitizeMessage(msg, viewerToken)}`,
        "UPSTREAM",
        502,
      );
    }

    if (!response.ok) {
      const code =
        response.status === 401
          ? "UNAUTHORIZED"
          : response.status === 403
            ? "FORBIDDEN"
            : "UPSTREAM";
      const status =
        response.status === 401 || response.status === 403
          ? response.status
          : 502;
      throw new AppApiError(
        `App API returned HTTP ${response.status}.`,
        code,
        status,
      );
    }

    let payload: GraphQLPayload<T>;
    try {
      payload = (await response.json()) as GraphQLPayload<T>;
    } catch {
      throw new AppApiError("Invalid JSON from App API.", "UPSTREAM", 502);
    }

    if (payload.errors && payload.errors.length > 0) {
      const first = payload.errors[0];
      const code = first.extensions?.code ?? "UPSTREAM";
      const msg = sanitizeMessage(
        payload.errors
          .map((error) => error.message ?? "App API request failed.")
          .join("; "),
        viewerToken,
      );
      throw new AppApiError(
        msg,
        code,
        statusForErrorCode(code),
        first.extensions?.details,
      );
    }

    if (payload.data === undefined) {
      throw new AppApiError("Empty response from App API.", "UPSTREAM", 502);
    }

    return payload.data;
  }

  /**
   * Collect all pages from a limit/offset GraphQL query with an explicit
   * safety cap so unbounded datasets cannot exhaust App Pod memory.
   */
  async paginate<T>(
    fetchPage: (offset: number, limit: number) => Promise<PageResult<T>>,
    pageSize = 200,
    maxPages = 25,
  ): Promise<T[]> {
    const out: T[] = [];
    for (let page = 0; page < maxPages; page++) {
      const offset = page * pageSize;
      const { items, total } = await fetchPage(offset, pageSize);
      out.push(...items);
      if (
        items.length === 0 ||
        out.length >= total ||
        items.length < pageSize
      ) {
        break;
      }
    }
    return out;
  }
}
