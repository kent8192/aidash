import { useQueryClient } from "@tanstack/react-query";
import { Outlet, useParams } from "@tanstack/react-router";
import { useEffect, useMemo } from "react";
import { BillingNotice } from "@slots/billing";
import { keepOnly } from "../api/queries";
import { useSession } from "../session";
import { TenantContext } from "../tenants/context";
import { administers } from "../tenants/model";
import { useCopy } from "../ui";
import { WorkspaceProvider } from "../workspaces/context";
import { JoinPage } from "../workspaces/join-page";
import { awaitsJoin, placeOf } from "../workspaces/model";
import {
  rememberedTenant,
  rememberedWorkspace,
  rememberPlace,
} from "../workspaces/remembered";
import { AppShell } from "./app-shell";
import { shellCopy } from "./copy";
import { NoticePage } from "./notice-page";
import { Opening, usePlaces } from "./places";

/**
 * The one frame around every screen. It stays while screens change, and with
 * it whatever is open beside them.
 */
export const Frame = () => {
  const copy = useCopy(shellCopy);
  const client = useQueryClient();
  const { session } = useSession();
  const { ws, tenant: tenantId } = useParams({ strict: false });
  const { places, waiting, replacing } = usePlaces();
  const identity = session.identity_id;
  const value = useMemo(() => {
    const place =
      places &&
      placeOf(
        places,
        { ws, tenant: tenantId },
        {
          tenant: rememberedTenant(identity),
          workspace: (tenant) => rememberedWorkspace(identity, tenant),
        },
      );
    return (
      place && {
        ...place,
        tenants: places.tenants,
        workspaces: places.workspaces.filter(
          ({ tenant_id }) => tenant_id === place.tenant.id,
        ),
        identity,
        administers: administers(place.tenant.role),
      }
    );
  }, [places, ws, tenantId, identity]);
  const tenant = value?.tenant.id;
  const workspace = value?.workspace?.id ?? null;
  const workspaces = value?.workspaces;
  const joined = value?.workspace?.is_member ? workspace : null;
  useEffect(() => {
    if (tenant && workspaces)
      keepOnly(client, {
        tenant,
        workspace,
        tenantWorkspaces: new Set(workspaces.map(({ id }) => id)),
      });
  }, [client, tenant, workspace, workspaces]);
  useEffect(() => {
    if (tenant) rememberPlace(identity, tenant, joined);
  }, [identity, tenant, joined]);
  if (value)
    return (
      <TenantContext value={value}>
        <BillingNotice />
        <AppShell>
          <Outlet />
        </AppShell>
      </TenantContext>
    );
  if (!places || replacing) return <Opening query={waiting} />;
  return ws === undefined ? (
    <NoticePage
      title={copy.tenantUnavailable}
      body={copy.tenantUnavailableBody}
      action={copy.openAnother}
    />
  ) : (
    <NoticePage
      title={copy.unavailable}
      body={copy.unavailableBody}
      action={copy.openAnother}
    />
  );
};

/** The screens of one Workspace, once the person is in it. */
export const WorkspaceArea = () => {
  const { ws } = useParams({ from: "/signed-in/w/$ws" });
  const { places } = usePlaces();
  const workspace = places?.workspaces.find(({ id }) => id === ws);
  // The frame has said already that such a Workspace is not open.
  if (!workspace) return null;
  return (
    // Drafts and open dialogs belong to the Workspace they were made in.
    <WorkspaceProvider key={ws} workspace={workspace}>
      {awaitsJoin(workspace) ? <JoinPage /> : <Outlet />}
    </WorkspaceProvider>
  );
};

/** The screens of one Tenant; what they hold is about that Tenant alone. */
export const TenantArea = () => {
  const { tenant } = useParams({ from: "/signed-in/t/$tenant" });
  return <Outlet key={tenant} />;
};
