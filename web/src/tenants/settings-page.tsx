import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { Plus } from "lucide-react";
import { useState } from "react";
import { messageOf } from "../api/errors";
import { FoldRow } from "../components/fold-row";
import { FormFooter, onSubmit } from "../components/form";
import {
  Alert,
  Check,
  EmptyState,
  Hint,
  MainColumn,
  RowList,
  ScreenHeader,
  Section,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import type { Workspace } from "../api/types";
import { ConfiguratorModelSection } from "../configurator/model-setting";
import { shellCopy } from "../shell/copy";
import { WorkspaceIcon } from "../shell/place-switcher";
import { Field, useCopy } from "../ui";
import { WorkspaceProvider } from "../workspaces/context";
import { CreateWorkspaceDialog } from "../workspaces/create-workspace";
import { JoinForm } from "../workspaces/join-form";
import {
  awaitsJoin,
  mayDelete,
  orderWorkspaces,
  picksPeople,
} from "../workspaces/model";
import { NetworkForm } from "../workspaces/network-form";
import { NameForm, WorkspaceSettings } from "../workspaces/settings";
import { useTenant } from "./context";
import { tenantCopy } from "./copy";
import { DeleteTenantDialog } from "./delete-dialog";
import { DependencyPolicySection } from "./dependency-policy-section";
import { MembersSection } from "./members-section";
import { assignsRoles, hasOtherPlaces } from "./model";
import { useTenantUpdate } from "./use-update";

/** The settings of a Tenant and of every Workspace in it. */
export const SettingsPage = () => {
  const copy = useCopy(tenantCopy);
  const shell = useCopy(shellCopy);
  const { tenant, tenants, workspaces, administers } = useTenant();
  const several = hasOtherPlaces(tenants, workspaces);
  return (
    <>
      <ScreenHeader
        title={shell.settings}
        section={several && tenant.label}
        status={
          several && (
            <StateBadge tone="neutral">{copy.kinds[tenant.kind]}</StateBadge>
          )
        }
      />
      <MainColumn>
        {several && administers && <TenantNameForm key={tenant.label} />}
        {tenant.kind === "shared" && <MembersSection />}
        <WorkspacesSection alone={!several} />
        {tenant.kind === "shared" && administers && <McpClientsSection />}
        {administers && <ConfiguratorModelSection />}
        {administers && <DependencyPolicySection />}
        {assignsRoles(tenant) && <DeleteSection />}
      </MainColumn>
    </>
  );
};

const TenantNameForm = () => {
  const copy = useCopy(tenantCopy);
  const { tenant } = useTenant();
  const update = useTenantUpdate(tenant);
  const [label, setLabel] = useState(tenant.label);
  return (
    <form
      className="grid gap-3"
      onSubmit={onSubmit(() => update.mutate({ label: label.trim() }))}
    >
      <Field label={copy.nameOfTenant}>
        <Input
          required
          maxLength={80}
          value={label}
          onChange={(event) => setLabel(event.target.value)}
        />
      </Field>
      <FormFooter
        label={copy.save}
        pending={update.isPending}
        disabled={!label.trim() || label.trim() === tenant.label}
        error={update.error}
      />
    </form>
  );
};

const WorkspacesSection = ({
  alone,
}: {
  /** Whether the person has this one Workspace and nothing else. */
  alone: boolean;
}) => {
  const copy = useCopy(tenantCopy);
  const { workspaces, administers } = useTenant();
  const { workspace: named } = useSearch({
    from: "/signed-in/t/$tenant/settings",
  });
  const navigate = useNavigate({ from: "/t/$tenant/settings" });
  const [creating, setCreating] = useState(false);
  const show = (workspace: string | undefined) =>
    void navigate({
      search: (known) => ({ ...known, workspace }),
      replace: true,
    });
  const [only] = workspaces;
  return (
    <Section
      title={copy.workspaces}
      description={copy.workspacesBody}
      action={
        administers && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => setCreating(true)}
          >
            <Plus aria-hidden />
            {copy.newWorkspace}
          </Button>
        )
      }
    >
      {workspaces.length === 0 ? (
        <EmptyState title={copy.noWorkspaces}>
          {copy.noWorkspacesBody}
        </EmptyState>
      ) : alone && only ? (
        <WorkspaceProvider workspace={only}>
          <NameForm key={only.label} />
          {administers && <NetworkForm key={JSON.stringify(only.network)} />}
        </WorkspaceProvider>
      ) : (
        <RowList>
          {orderWorkspaces(workspaces).map((workspace) => (
            <WorkspaceRow
              key={workspace.id}
              workspace={workspace}
              open={workspace.id === named}
              toggle={() =>
                show(workspace.id === named ? undefined : workspace.id)
              }
            />
          ))}
        </RowList>
      )}
      {creating && (
        <CreateWorkspaceDialog
          close={() => setCreating(false)}
          onCreated={() => setCreating(false)}
        />
      )}
    </Section>
  );
};

const WorkspaceRow = ({
  workspace,
  open,
  toggle,
}: {
  workspace: Workspace;
  open: boolean;
  toggle: () => void;
}) => {
  const copy = useCopy(tenantCopy);
  const shell = useCopy(shellCopy);
  const { workspaces, administers } = useTenant();
  const joined = !awaitsJoin(workspace);
  // A Member finds something to set only where people are picked.
  const more =
    administers || picksPeople(workspace) || mayDelete(workspace, workspaces);
  return (
    <FoldRow
      name={workspace.label}
      mark={<WorkspaceIcon workspace={workspace} />}
      badges={
        <>
          {workspace.access_mode === "restricted" && (
            <StateBadge tone="neutral">{shell.restricted}</StateBadge>
          )}
          {!joined && <StateBadge tone="warning">{shell.notJoined}</StateBadge>}
        </>
      }
      open={open && more}
      toggle={more ? toggle : undefined}
      end={
        joined && (
          <Button asChild variant="ghost" size="sm">
            <Link
              to="/w/$ws/tasks"
              params={{ ws: workspace.id }}
              aria-label={copy.openNamed(workspace.label)}
            >
              {copy.openWorkspace}
            </Link>
          </Button>
        )
      }
    >
      <WorkspaceProvider workspace={workspace}>
        {!joined && <JoinForm />}
        <WorkspaceSettings />
      </WorkspaceProvider>
    </FoldRow>
  );
};

const McpClientsSection = () => {
  const copy = useCopy(tenantCopy);
  const { tenant } = useTenant();
  const update = useTenantUpdate(tenant);
  const [optimistic, setOptimistic] = useState<boolean | null>(null);
  const enabled = optimistic ?? tenant.mcp_clients_enabled ?? true;
  return (
    <Section title={copy.mcpClients} description={copy.mcpClientsBody}>
      <Check
        checked={enabled}
        disabled={update.isPending}
        onChange={(event) => {
          const next = event.target.checked;
          setOptimistic(next);
          update.mutate(
            { mcp_clients_enabled: next },
            { onSettled: () => setOptimistic(null) },
          );
        }}
      >
        {copy.mcpClientsEnable}
      </Check>
      <Hint>{copy.mcpClientsDisabledNote}</Hint>
      {update.isError && <Alert>{messageOf(update.error)}</Alert>}
    </Section>
  );
};

const DeleteSection = () => {
  const copy = useCopy(tenantCopy);
  const { tenant } = useTenant();
  const [confirming, setConfirming] = useState(false);
  return (
    <Section title={copy.delete} description={copy.deleteBody}>
      <Button
        type="button"
        variant="destructive"
        className="justify-self-start"
        onClick={() => setConfirming(true)}
      >
        {copy.delete}
      </Button>
      {confirming && (
        <DeleteTenantDialog
          tenant={tenant}
          close={() => setConfirming(false)}
        />
      )}
    </Section>
  );
};
