// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { queryOptions } from "@tanstack/react-query";
import { path } from "@/api/client";
import { tenantKey } from "@/api/queries";
import { apiFetch } from "@/transport";

/** What one Tenant of a hosted installation pays for. */
export type TenantBilling = {
  plan: string;
  /** One of `troubles` once Runs are at risk; anything else is in order. */
  status: string;
  /** How many Runs the plan lets work at once, in all Workspaces together. */
  slots: number;
  monthly_budget_nanocredits: number | null;
  /** Where the payment is managed; only an Owner gets it. */
  portal_url: string | null;
  /** Who can put the payment in order. */
  owner_name: string | null;
};

const troubles = ["past_due", "suspended", "canceled"] as const;
export type Trouble = (typeof troubles)[number];
export const troubleOf = ({ status }: TenantBilling): Trouble | null =>
  troubles.find((trouble) => trouble === status) ?? null;

export const billingQuery = (tenant: string) =>
  queryOptions({
    queryKey: [...tenantKey(tenant), "billing"],
    queryFn: ({ signal }) =>
      apiFetch<TenantBilling>(path`/api/tenants/${tenant}/billing`, {
        signal,
      }),
    refetchInterval: 60_000,
  });
