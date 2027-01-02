import { useQuery, type UseQueryResult } from "@tanstack/react-query";
import { Navigate } from "@tanstack/react-router";
import { useMemo } from "react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import { Alert, Loading } from "../components/patterns";
import { useSession } from "../session";
import { useCopy } from "../ui";
import { startingWorkspace, type Places } from "../workspaces/model";
import { rememberedWorkspace } from "../workspaces/remembered";
import { AuthCard } from "./auth-card";
import { shellCopy } from "./copy";

/** Reading what is open to this person, before there is a frame to show it. */
export const Opening = ({ query }: { query: UseQueryResult<unknown> }) => {
  return (
    <AuthCard title="Aidash">
      <Loaded query={query}>{() => <Loading />}</Loaded>
    </AuthCard>
  );
};

/** Every Tenant and Workspace of this person, once both lists are here. */
export const usePlaces = () => {
  const tenants = useQuery(queries.tenants());
  const workspaces = useQuery(queries.workspaces());
  const places = useMemo(
    (): Places | null =>
      tenants.data && workspaces.data
        ? { tenants: tenants.data, workspaces: workspaces.data }
        : null,
    [tenants.data, workspaces.data],
  );
  return {
    places,
    /** The list to wait for, or to ask for again. */
    waiting: tenants.data ? workspaces : tenants,
    /** Right after someone joined, the lists they had are being replaced. */
    replacing: tenants.isFetching || workspaces.isFetching,
  };
};

/** `/`: the Workspace of the last visit, or the person's own first one. */
export const HomePage = () => {
  const copy = useCopy(shellCopy);
  const { session } = useSession();
  const { places, waiting } = usePlaces();
  if (!places) return <Opening query={waiting} />;
  const start = startingWorkspace(
    places.workspaces,
    rememberedWorkspace(session.identity_id),
    session.default_workspace_id,
  );
  if (start)
    return <Navigate to="/w/$ws/tasks" params={{ ws: start.id }} replace />;
  return (
    <AuthCard title="Aidash">
      <Alert retry={() => void waiting.refetch()}>{copy.noWorkspace}</Alert>
    </AuthCard>
  );
};
