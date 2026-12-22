/**
 * Route registration entry point.
 */

import type { TemplateApi } from "../api/client.ts";
import type { Router } from "../lib/router.ts";
import { registerActionRoutes } from "./actions.ts";
import { registerViewRoutes } from "./views.ts";

export interface AppDeps {
  api: TemplateApi;
  now: () => Date;
}

export function registerRoutes(router: Router<AppDeps>): void {
  registerViewRoutes(router);
  registerActionRoutes(router);
}
