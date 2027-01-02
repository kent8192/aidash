import { useContext } from "react";
import type { AgentHarness } from "../api/types";
import { useSession } from "../session";
import { TenantContext } from "../tenants/context";
import {
  type CapabilityScope,
  resolveHarnesses,
  resolveSubscriptionHarnesses,
} from "./engine";

export { type CapabilityScope, resolveHarnesses, resolveSubscriptionHarnesses };

/** The External Agents that can run in the requested scope; nobody is offered another. */
export const useHarnesses = (
  scope: CapabilityScope = "tenant",
): AgentHarness[] => {
  const { session } = useSession();
  const tenantCtx = useContext(TenantContext);
  return resolveHarnesses(
    session,
    tenantCtx?.tenant,
    tenantCtx?.workspace,
    scope,
  );
};

/** External Agents whose personal subscription can run isolated in the requested scope. */
export const useSubscriptionHarnesses = (
  scope: CapabilityScope = "tenant",
): AgentHarness[] => {
  const { session } = useSession();
  const tenantCtx = useContext(TenantContext);
  return resolveSubscriptionHarnesses(
    session,
    tenantCtx?.tenant,
    tenantCtx?.workspace,
    scope,
  );
};
