// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import type { PlanConnectionApi } from "@/plan-connection-api";

/** Cloud and Dedicated offer no Plan, so no screen asks this adapter (#248). */
export const selfHostedPlanConnections = false;
const unavailable = async (): Promise<never> => {
  throw new Error(
    "ChatGPT Plan Connections are unavailable on this deployment.",
  );
};
export const planConnectionApi: PlanConnectionApi = {
  status: unavailable,
  start: unavailable,
  complete: unavailable,
  received: unavailable,
  disconnect: unavailable,
  models: unavailable,
};
