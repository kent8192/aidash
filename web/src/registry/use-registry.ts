import {
  queryOptions,
  useQueries,
  useQuery,
  type UseQueryResult,
} from "@tanstack/react-query";
import { useEngineSupply } from "../agents/use-engine-supply";
import { useSubscriptionHarnesses } from "../agents/use-harnesses";
import { queries, registry, type RegistryKind } from "../api/queries";
import { usePlanOffer } from "../connections/use-plan-offer";
import { useTenant } from "../tenants/context";
import { usableModels, usesPersonalSignIn } from "../tenants/model";
import { useCopy } from "../ui";
import { registryCopy } from "./copy";
import { personalEntries, registryKinds, type RegistryEntry } from "./model";

/** One list of a Registry as rows. */
export const entriesOf = (kind: RegistryKind, tenant: string) => {
  switch (kind) {
    case "agents":
      return queryOptions({
        ...registry.agents(tenant),
        select: (all) =>
          all.map((item): RegistryEntry => ({ kind, id: item.id, item })),
      });
    case "skills":
      return queryOptions({
        ...registry.skills(tenant),
        select: (all) =>
          all.map((item): RegistryEntry => ({ kind, id: item.id, item })),
      });
    case "plugins":
      return queryOptions({
        ...registry.plugins(tenant),
        select: (all) =>
          all.map((item): RegistryEntry => ({ kind, id: item.id, item })),
      });
    case "scripts":
      return queryOptions({
        ...registry.scripts(tenant),
        select: (all) =>
          all.map((item): RegistryEntry => ({ kind, id: item.id, item })),
      });
    case "images":
      return queryOptions({
        ...registry.images(tenant),
        select: (view) =>
          view.images.map(
            (item): RegistryEntry => ({ kind, id: item.id, item }),
          ),
      });
    case "connections":
      return queryOptions({
        ...registry.connections(tenant),
        select: (all) =>
          all.map((item): RegistryEntry => ({ kind, id: item.id, item })),
      });
    case "models":
      return queryOptions({
        ...registry.models(tenant),
        select: (all) =>
          all.map((item): RegistryEntry => ({ kind, id: item.id, item })),
      });
  }
};

/** Everything in the Registry of the open Tenant. */
export const useRegistry = () => {
  const copy = useCopy(registryCopy);
  const { tenant } = useTenant();
  const personal = usesPersonalSignIn(tenant.kind);
  const offersPlan = usePlanOffer();
  const subscriptionHarnesses = useSubscriptionHarnesses();
  const lists = useQueries({
    queries: registryKinds.map((kind) => entriesOf(kind, tenant.id)),
  });
  const profiles = useQuery({
    ...queries.profiles(tenant.id),
    enabled: personal,
  });
  const plan = useQuery({ ...queries.plan(tenant.id), enabled: offersPlan });
  const models = useQuery(registry.models(tenant.id)).data;
  const connections = useQuery(registry.connections(tenant.id)).data;
  const imagesView = useQuery(registry.images(tenant.id)).data;
  const usable = models && usableModels(tenant.kind, models);
  const entries = lists
    .flatMap(({ data }) => data ?? [])
    .filter(({ kind, id }) =>
      kind === "models" ? usable?.some((model) => model.id === id) : true,
    );
  if (personal && profiles.data)
    entries.push(
      ...personalEntries(
        profiles.data,
        subscriptionHarnesses,
        offersPlan ? (plan.data ?? null) : undefined,
      ),
    );
  return {
    entries,
    imagesView,
    /** What Agents can run on; `undefined` until all of it is read. */
    supply: useEngineSupply(models, connections),
    /** Each read behind it, so that one that failed can be named. */
    lists: [
      ...registryKinds.map((kind, at) => ({
        name: copy.kinds[kind],
        query: lists[at] as UseQueryResult<unknown>,
      })),
      ...(personal
        ? [{ name: copy.signIns, query: profiles as UseQueryResult<unknown> }]
        : []),
    ],
  };
};
