/**
 * Built-in Collection View App Server (#1658).
 *
 * Implements the web-standard `export default { fetch(request) }` contract
 * and wires the App API client to the routes.
 */

import { CollectionApi } from "./api/client.ts";
import { formatErrorDetails } from "./domain/model.ts";
import {
  AppApiClient,
  AppApiError,
  type AppApiClientOptions,
} from "./lib/app_api.ts";
import { Router } from "./lib/router.ts";
import { registerRoutes, type AppDeps } from "./routes/index.ts";
import { renderAlertBanner, renderConflictBanner } from "./views/components.ts";
import { renderFailedDrawer } from "./views/drawers.ts";

export function createHandler(
  options: AppApiClientOptions = {},
): (request: Request) => Promise<Response> {
  const deps: AppDeps = { api: new CollectionApi(new AppApiClient(options)) };
  const router = new Router<AppDeps>({
    renderError: (message, _status, code, { error, request }) => {
      const target = request.headers.get("hx-target");
      const pathname = new URL(request.url).pathname;
      const inDrawer = target === "drawer-error";
      const banner =
        code === "VERSION_CONFLICT"
          ? inDrawer &&
            request.method === "POST" &&
            /^\/records\/[^/]+$/.test(pathname)
            ? renderConflictBanner(message, pathname, "#drawer")
            : renderConflictBanner(message)
          : renderAlertBanner(
              message,
              formatErrorDetails(
                error instanceof AppApiError ? error.details : undefined,
              ),
            );
      return target === "drawer" ? renderFailedDrawer(banner) : banner;
    },
  });
  registerRoutes(router);
  return (request) => router.handle(request, deps);
}

export default {
  fetch: createHandler(),
};
