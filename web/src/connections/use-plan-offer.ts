import { selfHostedPlanConnections } from "@slots/plan-connections";
import { useTenant } from "../tenants/context";
import { usesPersonalSignIn } from "../tenants/model";

/** Whether the person can pay with their own ChatGPT Plan in this Tenant. */
export const usePlanOffer = (): boolean => {
  const { tenant } = useTenant();
  return selfHostedPlanConnections && usesPersonalSignIn(tenant.kind);
};
