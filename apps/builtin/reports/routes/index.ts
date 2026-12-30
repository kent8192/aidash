/** Registers every route of the app. */

import type { Router } from "../lib/router.ts";
import { registerCollectionRoutes } from "./collections.ts";
import type { AppDeps } from "./deps.ts";
import { registerFollowRoutes } from "./follows.ts";
import { registerKgiRoutes } from "./kgis.ts";
import { registerKpiRoutes } from "./kpis.ts";
import { registerMeasurementRoutes } from "./measurements.ts";
import { registerViewRoutes } from "./views.ts";

export function registerRoutes(router: Router<AppDeps>): void {
  registerViewRoutes(router);
  registerCollectionRoutes(router);
  registerKgiRoutes(router);
  registerKpiRoutes(router);
  registerMeasurementRoutes(router);
  registerFollowRoutes(router);
}
