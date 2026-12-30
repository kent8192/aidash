// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { test as dashboard } from "../../../../web/tests/workspace-fixture";
import type { TenantBilling } from "../../src/billing";

export const portal = "https://billing.example.test/session";

/** The dashboard in front of a hosted installation that signs in with GCIP. */
export const test = dashboard.extend<{
  hosted: {
    /** What `/auth/config` names. */
    provider: string;
    /** Writes down what a Tenant pays for, as an Owner gets to see it. */
    subscribe: (tenant: string, given?: Partial<TenantBilling>) => void;
  };
}>({
  hosted: [
    async ({ page, world }, provide) => {
      const subscribe = (
        tenant: string,
        given: Partial<TenantBilling> = {},
      ) => {
        world.registries[tenant].billing = {
          plan: "Team",
          status: "active",
          slots: 5,
          monthly_budget_nanocredits: null,
          portal_url: portal,
          owner_name: "Aki",
          ...given,
        };
      };
      for (const tenant of Object.keys(world.registries)) subscribe(tenant);
      const hosted = { provider: "gcip", subscribe };
      await page.route("**/auth/config", (route) =>
        route.fulfill({ json: { enabled: true, provider: hosted.provider } }),
      );
      await provide(hosted);
    },
    { auto: true },
  ],
});
export { catchUp, expect } from "../../../../web/tests/workspace-fixture";
