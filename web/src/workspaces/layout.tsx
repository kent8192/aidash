import {
  useQuery,
  useQueryClient,
  type UseQueryResult,
} from "@tanstack/react-query";
import { Navigate, Outlet, useParams } from "@tanstack/react-router";
import { useEffect, useMemo, useRef } from "react";
import { BillingNotice } from "@slots/billing";
import { forgetWorkspace, queries } from "../api/queries";
import type { Workspace } from "../api/types";
import { Loaded } from "../components/form";
import { Alert, Loading } from "../components/patterns";
import { useSession } from "../session";
import { AppShell } from "../shell/app-shell";
import { AuthCard } from "../shell/auth-card";
import { shellCopy } from "../shell/copy";
import { NoticePage } from "../shell/notice-page";
import { useCopy } from "../ui";
import { WorkspaceContext } from "./context";
import { isOwner, startingWorkspace } from "./model";
import { rememberedWorkspace, rememberWorkspace } from "./remembered";

/** Reading which Workspaces are open, before there is a frame to show one in. */
function Opening({ query }: { query: UseQueryResult<Workspace[]> }) {
  return (
    <AuthCard title="Aidash">
      <Loaded query={query}>{() => <Loading />}</Loaded>
    </AuthCard>
  );
}

/** Opens the Workspace the address names, or says that it is not open. */
export function WorkspaceLayout() {
  const copy = useCopy(shellCopy);
  const { ws } = useParams({ from: "/signed-in/w/$ws" });
  const { session } = useSession();
  const client = useQueryClient();
  const query = useQuery(queries.workspaces());
  const workspaces = query.data;
  const identity = session.identity_id;
  const value = useMemo(() => {
    const workspace = workspaces?.find((entry) => entry.id === ws);
    return workspaces && workspace
      ? {
          workspace,
          workspaces,
          identity,
          owner: isOwner(workspace, identity),
        }
      : null;
  }, [workspaces, ws, identity]);
  const open = value !== null;
  const previous = useRef(ws);
  useEffect(() => {
    // Nothing read in one Workspace lingers once another one is open.
    if (previous.current !== ws) forgetWorkspace(client, previous.current);
    previous.current = ws;
    if (open) rememberWorkspace(identity, ws);
  }, [client, identity, open, ws]);
  if (value)
    return (
      // Drafts and open dialogs belong to the Workspace they were made in.
      <WorkspaceContext key={ws} value={value}>
        <BillingNotice />
        <AppShell>
          <Outlet />
        </AppShell>
      </WorkspaceContext>
    );
  // Right after someone joined, the list they had is still being replaced.
  if (!workspaces || query.isFetching) return <Opening query={query} />;
  return (
    <NoticePage
      title={copy.unavailable}
      body={copy.unavailableBody}
      action={copy.openAnother}
    />
  );
}

/** `/`: the Workspace of the last visit, or the Personal Workspace. */
export function HomePage() {
  const copy = useCopy(shellCopy);
  const { session } = useSession();
  const query = useQuery(queries.workspaces());
  if (!query.data) return <Opening query={query} />;
  const start = startingWorkspace(
    query.data,
    rememberedWorkspace(session.identity_id),
  );
  if (start)
    return <Navigate to="/w/$ws/tasks" params={{ ws: start.id }} replace />;
  return (
    <AuthCard title="Aidash">
      <Alert retry={() => void query.refetch()}>{copy.noWorkspace}</Alert>
    </AuthCard>
  );
}
