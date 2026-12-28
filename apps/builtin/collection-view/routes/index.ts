/** Registers every route of the app. */

import type { CollectionApi } from "../api/client.ts";
import type { Router } from "../lib/router.ts";
import { registerActionRoutes } from "./actions.ts";
import { registerViewRoutes } from "./views.ts";

export interface AppDeps {
  api: CollectionApi;
}

export function registerRoutes(router: Router<AppDeps>): void {
  registerViewRoutes(router);
  registerActionRoutes(router);
}
