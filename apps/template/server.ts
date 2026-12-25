/**
 * Thin HTTP entrypoint for an Aidash Tenant App.
 *
 * Keep `server.ts` small: wire dependencies (`AppApiClient`, `TemplateApi`,
 * `Router`) and delegate HTTP handlers, GraphQL queries, domain rules, and
 * HTMX views to `routes/`, `api/`, `domain/`, and `views/`.
 */

import { TemplateApi } from "./api/client.ts";
import { AppApiClient, type AppApiClientOptions } from "./lib/app_api.ts";
import { Router } from "./lib/router.ts";
import { registerRoutes, type AppDeps } from "./routes/index.ts";
import { alertBanner, drawerShell } from "./views/components.ts";

export interface HandlerOptions extends AppApiClientOptions {
  now?: () => Date;
}

export function createHandler(
  options: HandlerOptions = {},
): (request: Request) => Promise<Response> {
  const client = new AppApiClient(options);
  const deps: AppDeps = {
    api: new TemplateApi(client),
    now: options.now ?? (() => new Date()),
  };
  const router = new Router<AppDeps>({
    renderError: (message, status, _code, { request }) => {
      const alert = alertBanner(message, status === 409 ? "warning" : "error");
      // A form that did not load leaves a drawer that says so and can be closed.
      return request.headers.get("hx-target") === "drawer"
        ? drawerShell("Could not open", alert)
        : alert;
    },
  });
  registerRoutes(router);

  return (request: Request) => router.handle(request, deps);
}

export default {
  fetch: createHandler(),
};
