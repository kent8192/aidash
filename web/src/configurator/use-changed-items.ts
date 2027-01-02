import { useQuery } from "@tanstack/react-query";
import { useSearch } from "@tanstack/react-router";
import { useMemo } from "react";
import { queries } from "../api/queries";
import { useTenant } from "../tenants/context";
import { changedItems } from "./turn";
import { liveTurn } from "./use-session";

/**
 * What the open session of the Tenant Configurator has just written, so that
 * the screen beside it can point there. Nothing while the panel is closed.
 */
export const useChangedItems = (): ReadonlySet<string> => {
  const { tenant } = useTenant();
  const { configurator: session = "" } = useSearch({
    from: "/signed-in/t/$tenant/registry",
  });
  // The panel reads the session; this only looks at what it has.
  const messages = useQuery({
    ...queries.configuratorSession(tenant.id, session),
    enabled: false,
  }).data?.messages;
  const live = useQuery(liveTurn(tenant.id, session)).data;
  return useMemo(
    () => changedItems(messages ?? [], live ?? null),
    [messages, live],
  );
};
