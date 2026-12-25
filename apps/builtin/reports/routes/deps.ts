/** What every route is given. */

import type { AppApiClient } from "../lib/app_api.ts";

export interface AppDeps {
  api: AppApiClient;
  now: () => Date;
}
