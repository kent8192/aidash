// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import * as data from "../../../../web/tests/workspace-data";
import { test as dashboard } from "../../../../web/tests/workspace-fixture";

type Account = {
  subscription: {
    tier: string;
    slots: number;
    status: "active" | "past_due" | "suspended" | "canceled";
    grace_ends_at?: string;
  } | null;
  slot_limit: number | null;
  active_slots: number;
};
type Hosted = {
  /** What `/auth/config` names. */
  provider: string;
  /** What each Workspace pays for; without an entry it has no subscription. */
  accounts: Record<string, Partial<Account>>;
  /** Every change of a Slot limit, as the page sent it. */
  changes: unknown[];
};

/** The answer of the billing route, by the server's own rules. */
function statement(workspace_id: string, given: Partial<Account> = {}) {
  const { subscription = null, slot_limit = null, active_slots = 0 } = given;
  const stopped =
    subscription !== null &&
    subscription.status !== "active" &&
    !(
      subscription.status === "past_due" &&
      Date.parse(subscription.grace_ends_at ?? "") > data.NOW
    );
  const ceilings = [
    slot_limit,
    subscription && (stopped ? 0 : subscription.slots),
  ].filter((slots) => slots !== null);
  return {
    workspace_id,
    month: "2026-12",
    monthly_budget_nanocredits: null,
    spent_nanocredits: 0,
    reserved_nanocredits: 0,
    slot_limit,
    effective_slots: ceilings.length > 0 ? Math.min(...ceilings) : null,
    active_slots,
    tier: subscription?.tier ?? null,
    status: subscription?.status ?? null,
    subscription_slots: subscription?.slots ?? null,
    grace_ends_at: subscription?.grace_ends_at ?? null,
  };
}

/** The dashboard in front of a hosted installation that signs in with GCIP. */
export const test = dashboard.extend<{ hosted: Hosted }>({
  hosted: [
    async ({ page, world }, provide) => {
      const hosted: Hosted = { provider: "gcip", accounts: {}, changes: [] };
      await page.route("**/auth/config", (route) =>
        route.fulfill({ json: { enabled: true, provider: hosted.provider } }),
      );
      await page.route("**/api/workspaces/*/billing", (route) => {
        const request = route.request();
        const id = new URL(request.url()).pathname.split("/")[3];
        const refuse = (status: number, error: string) =>
          route.fulfill({ status, json: { error } });
        const workspace = world.workspaces.find((entry) => entry.id === id);
        if (!world.session) return refuse(401, "UNAUTHENTICATED");
        if (!workspace) return refuse(404, "Workspace not found");
        if (request.method() === "PATCH") {
          hosted.changes.push(request.postDataJSON());
          if (workspace.owner_identity_id !== world.session.identity_id)
            return refuse(403, "Only the Owner can do this");
          hosted.accounts[id] = {
            ...hosted.accounts[id],
            ...request.postDataJSON(),
          };
        }
        return route.fulfill({ json: statement(id, hosted.accounts[id]) });
      });
      await provide(hosted);
    },
    { auto: true },
  ],
});
export { expect } from "../../../../web/tests/workspace-fixture";
