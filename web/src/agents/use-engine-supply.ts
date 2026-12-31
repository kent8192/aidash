import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { Connection, Model } from "../api/types";
import { useTenant } from "../tenants/context";
import { usesPersonalSignIn } from "../tenants/model";
import type { EngineSupply } from "./engine";
import { useHarnesses } from "./use-harnesses";

/**
 * What Agents can run on here. There is none until everything is read, so that
 * nobody is told that something is missing while it is only on its way.
 */
export const useEngineSupply = (
  models: Model[] | undefined,
  connections: Connection[] | undefined,
): EngineSupply | undefined => {
  const { tenant } = useTenant();
  const harnesses = useHarnesses();
  const personal = usesPersonalSignIn(tenant.kind);
  const read = useQuery({ ...queries.profiles(tenant.id), enabled: personal });
  const profiles = personal ? read.data : [];
  return models && connections && profiles
    ? { kind: tenant.kind, models, connections, profiles, harnesses }
    : undefined;
};
