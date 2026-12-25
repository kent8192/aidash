/**
 * Built-in Reports App Server (#1868).
 *
 * Implements the web-standard `export default { fetch(request) }` contract.
 * Placement settings are always read live from the App API
 * (`placementSettings`), never from query parameters or browser bridge messages
 * (#1658 decision 37). All rendering is deterministic and model-free.
 */

import { type Messages, messages } from "./domain/i18n.ts";
import { wordError } from "./domain/refusals.ts";
import {
  AppApiClient,
  type AppApiClientOptions,
  AppApiError,
} from "./lib/app_api.ts";
import { Router } from "./lib/router.ts";
import type { AppDeps } from "./routes/deps.ts";
import { registerRoutes } from "./routes/index.ts";
import { refusalFor } from "./routes/request.ts";
import { renderAlertBanner } from "./views/components.ts";

export interface HandlerOptions extends AppApiClientOptions {
  now?: () => Date;
}

/** Refusals of the router's own, which happen before the viewer is known. */
const ROUTER_REFUSALS: Record<string, (m: Messages) => string> = {
  UNAUTHORIZED: (m) => m.noSession,
  NOT_FOUND: (m) => m.notFound,
  METHOD_NOT_ALLOWED: (m) => m.methodNotAllowed,
};

export function createHandler({
  now = () => new Date(),
  ...options
}: HandlerOptions = {}): (request: Request) => Promise<Response> {
  const deps: AppDeps = { api: new AppApiClient(options), now };
  const router = new Router<AppDeps>({
    renderError: (message, _status, code, { request, error }) => {
      // Until the viewer is known, the browser says which language to use.
      const m = messages(request.headers.get("accept-language"));
      const say = error === undefined ? ROUTER_REFUSALS[code] : undefined;
      return refusalFor(
        request,
        renderAlertBanner(
          error instanceof AppApiError
            ? wordError(error, m)
            : say
              ? say(m)
              : message,
        ),
        m,
      );
    },
  });
  registerRoutes(router);
  return (request) => router.handle(request, deps);
}

export default {
  fetch: createHandler(),
};
