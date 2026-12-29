/**
 * Declarative `URLPattern`-based HTTP router for Deno Tenant Apps.
 *
 * Replaces ad-hoc `if (method === ... && regex.exec(pathname))` chains with
 * typed path parameter decoding, automatic 404/405 responses, Viewer Token
 * enforcement, and centralized error sanitization.
 */

import { AppApiError, extractViewerToken, sanitizeMessage } from "./app_api.ts";
import { html, type SafeHtml } from "./html.ts";
import { htmlResponse } from "./htmx.ts";

export type HttpMethod = "GET" | "POST" | "PUT" | "PATCH" | "DELETE";

export interface RouteContext<TDeps = unknown> {
  request: Request;
  url: URL;
  params: Record<string, string>;
  viewerToken: string;
  deps: TDeps;
}

export type RouteHandler<TDeps = unknown> = (
  ctx: RouteContext<TDeps>,
) => Promise<Response> | Response;

interface RegisteredRoute<TDeps> {
  method: HttpMethod;
  pattern: URLPattern;
  handler: RouteHandler<TDeps>;
}

/** Renders a refusal. `error` is what a handler threw, if one did. */
export type ErrorRenderer = (
  message: string,
  status: number,
  code: string,
  context: { request: Request; error?: unknown },
) => SafeHtml;

export interface RouterOptions {
  /** Whether routes require `x-aidash-viewer-token` (default: `true`). */
  requireViewerToken?: boolean;
  /** Custom error renderer returning an HTML fragment for the error status. */
  renderError?: ErrorRenderer;
}

function defaultErrorFragment(message: string): SafeHtml {
  return html`<div class="app-alert app-alert-error" role="alert">
    ${message}
  </div>`;
}

export class Router<TDeps = unknown> {
  readonly #routes: RegisteredRoute<TDeps>[] = [];
  readonly #requireViewerToken: boolean;
  readonly #renderError: ErrorRenderer;

  constructor(options: RouterOptions = {}) {
    this.#requireViewerToken = options.requireViewerToken ?? true;
    this.#renderError = options.renderError ?? defaultErrorFragment;
  }

  on(method: HttpMethod, pathname: string, handler: RouteHandler<TDeps>): this {
    this.#routes.push({
      method,
      pattern: new URLPattern({ pathname }),
      handler,
    });
    return this;
  }

  get(pathname: string, handler: RouteHandler<TDeps>): this {
    return this.on("GET", pathname, handler);
  }

  post(pathname: string, handler: RouteHandler<TDeps>): this {
    return this.on("POST", pathname, handler);
  }

  put(pathname: string, handler: RouteHandler<TDeps>): this {
    return this.on("PUT", pathname, handler);
  }

  patch(pathname: string, handler: RouteHandler<TDeps>): this {
    return this.on("PATCH", pathname, handler);
  }

  delete(pathname: string, handler: RouteHandler<TDeps>): this {
    return this.on("DELETE", pathname, handler);
  }

  async handle(request: Request, deps: TDeps): Promise<Response> {
    const url = new URL(request.url);
    const method = request.method.toUpperCase() as HttpMethod;

    const viewerToken = extractViewerToken(request);
    if (this.#requireViewerToken && !viewerToken) {
      return htmlResponse(
        this.#renderError(
          "Missing viewer authentication token.",
          401,
          "UNAUTHORIZED",
          { request },
        ),
        401,
      );
    }

    const allowedMethods = new Set<HttpMethod>();
    for (const route of this.#routes) {
      const match = route.pattern.exec({ pathname: url.pathname });
      if (!match) continue;
      if (route.method !== method) {
        allowedMethods.add(route.method);
        continue;
      }

      const params: Record<string, string> = {};
      for (const [key, rawValue] of Object.entries(
        match.pathname.groups ?? {},
      )) {
        if (rawValue === undefined) continue;
        try {
          params[key] = decodeURIComponent(rawValue);
        } catch {
          return htmlResponse(
            this.#renderError(
              "Malformed URL path parameter.",
              400,
              "INVALID_PATH",
              { request },
            ),
            400,
          );
        }
      }

      try {
        return await route.handler({
          request,
          url,
          params,
          viewerToken: viewerToken ?? "",
          deps,
        });
      } catch (err) {
        return this.#handleError(err, request, viewerToken ?? "");
      }
    }

    if (allowedMethods.size > 0) {
      const allow = [...allowedMethods].sort().join(", ");
      return htmlResponse(
        this.#renderError(
          `Method ${method} is not allowed for ${url.pathname}.`,
          405,
          "METHOD_NOT_ALLOWED",
          { request },
        ),
        405,
        { allow },
      );
    }

    return htmlResponse(
      this.#renderError("Route not found.", 404, "NOT_FOUND", { request }),
      404,
    );
  }

  #handleError(err: unknown, request: Request, viewerToken: string): Response {
    const context = { request, error: err };
    if (err instanceof AppApiError) {
      const safeMsg = sanitizeMessage(err.message, viewerToken);
      return htmlResponse(
        this.#renderError(safeMsg, err.status, err.code, context),
        err.status,
      );
    }
    const rawMsg = err instanceof Error ? err.message : String(err);
    const safeMsg = sanitizeMessage(rawMsg, viewerToken);
    return htmlResponse(
      this.#renderError(
        safeMsg || "Internal app error.",
        500,
        "INTERNAL",
        context,
      ),
      500,
    );
  }
}
