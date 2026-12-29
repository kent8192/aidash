// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { queryOptions } from "@tanstack/react-query";
import { path } from "@/api/client";
import { workspaceKey } from "@/api/queries";
import { apiFetch } from "@/transport";

type Subscription =
  | { status: null; tier: null; subscription_slots: null; grace_ends_at: null }
  | {
      status: "active" | "suspended" | "canceled";
      tier: string;
      subscription_slots: number;
      grace_ends_at: null;
    }
  | {
      status: "past_due";
      tier: string;
      subscription_slots: number;
      grace_ends_at: string;
    };

/** What one Workspace of a hosted installation pays for and how it uses it. */
export type WorkspaceBilling = Subscription & {
  workspace_id: string;
  month: string;
  monthly_budget_nanocredits: number | null;
  spent_nanocredits: number;
  reserved_nanocredits: number;
  /** The Owner's own ceiling. It can only lower the subscription's. */
  slot_limit: number | null;
  /** What applies now: `null` for no ceiling, zero once a subscription stopped. */
  effective_slots: number | null;
  /** How many Runs hold a Slot. */
  active_slots: number;
};

const route = (ws: string) => path`/api/workspaces/${ws}/billing`;

export const billingQuery = (ws: string) =>
  queryOptions({
    queryKey: [...workspaceKey(ws), "billing"],
    queryFn: ({ signal }) => apiFetch<WorkspaceBilling>(route(ws), { signal }),
    refetchInterval: 60_000,
  });

export const saveSlotLimit = (ws: string, slot_limit: number | null) =>
  apiFetch<WorkspaceBilling>(route(ws), {
    method: "PATCH",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ slot_limit }),
  });
