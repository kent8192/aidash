import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { Connection, Model } from "../api/types";
import { usePlanOffer } from "../connections/use-plan-offer";
import { useTenant } from "../tenants/context";
import { usesPersonalSignIn } from "../tenants/model";
import type { EngineSupply } from "./engine";
import {
  type CapabilityScope,
  useHarnesses,
  useSubscriptionHarnesses,
} from "./use-harnesses";

/**
 * What Agents can run on here. There is none until everything is read, so that
 * nobody is told that something is missing while it is only on its way.
 */
export const useEngineSupply = (
  models: Model[] | undefined,
  connections: Connection[] | undefined,
  scope: CapabilityScope = "tenant",
): EngineSupply | undefined => {
  const { tenant } = useTenant();
  const harnesses = useHarnesses(scope);
  const subscriptionHarnesses = useSubscriptionHarnesses(scope);
  const personal = usesPersonalSignIn(tenant.kind);
  const offersPlan = usePlanOffer();
  const read = useQuery({ ...queries.profiles(tenant.id), enabled: personal });
  const planQuery = useQuery({
    ...queries.plan(tenant.id),
    enabled: offersPlan,
  });
  const profiles = personal ? read.data : [];
  const planReady = !offersPlan || planQuery.data !== undefined;
  return models && connections && profiles && planReady
    ? {
        kind: tenant.kind,
        models,
        connections,
        profiles,
        harnesses,
        subscriptionHarnesses,
        plan: offersPlan ? (planQuery.data ?? null) : undefined,
      }
    : undefined;
};
