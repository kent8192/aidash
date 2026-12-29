import type { PlanConnectionApi } from "../plan-connection-api";
import { api } from "../api/client";

/** Self-hosted alone exposes Plan endpoints; hosted builds replace this entire adapter (#248). */
export const selfHostedPlanConnections = true;
export const planConnectionApi: PlanConnectionApi = {
  status: api.plan.status,
  start: api.plan.authorize,
  complete: api.plan.complete,
  received: api.plan.receive,
  disconnect: api.plan.disconnect,
  models: async (workspace, options) =>
    (await api.models.list(workspace, options)).filter(
      (model) => model.source.kind === "chatgpt_plan",
    ),
};
