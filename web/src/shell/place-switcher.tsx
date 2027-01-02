import { Link } from "@tanstack/react-router";
import {
  Building2,
  Check,
  ChevronDown,
  Folder,
  FolderLock,
  Plus,
  Settings,
  UserRound,
} from "lucide-react";
import { useState } from "react";
import type { TenantSummary, Workspace } from "../api/types";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import { cn } from "../lib/utils";
import { useTenant } from "../tenants/context";
import { administers, orderTenants } from "../tenants/model";
import { useCopy } from "../ui";
import { CreateWorkspaceDialog } from "../workspaces/create-workspace";
import { orderWorkspaces } from "../workspaces/model";
import { shellCopy } from "./copy";
import { usePlaces } from "./places";
import { menuItem } from "./styles";

const TenantIcon = ({ tenant }: { tenant: TenantSummary }) => {
  const Icon = tenant.kind === "personal" ? UserRound : Building2;
  return <Icon aria-hidden className="size-3.5 shrink-0" />;
};
export const WorkspaceIcon = ({ workspace }: { workspace: Workspace }) => {
  const Icon = workspace.access_mode === "restricted" ? FolderLock : Folder;
  return <Icon aria-hidden className="size-3.5 shrink-0" />;
};

/** Every Workspace of every Tenant, each under the name of its Tenant. */
export const PlaceList = ({ onNavigate }: { onNavigate: () => void }) => {
  const { tenants } = useTenant();
  const { places } = usePlaces();
  return (
    <div className="grid gap-2">
      {orderTenants(tenants).map((tenant) => (
        <TenantPlaces
          key={tenant.id}
          tenant={tenant}
          named={tenants.length > 1}
          workspaces={
            places?.workspaces.filter(
              ({ tenant_id }) => tenant_id === tenant.id,
            ) ?? []
          }
          onNavigate={onNavigate}
        />
      ))}
    </div>
  );
};

const TenantPlaces = ({
  tenant,
  named,
  workspaces,
  onNavigate,
}: {
  tenant: TenantSummary;
  /** Whether there are several Tenants to tell apart. */
  named: boolean;
  workspaces: Workspace[];
  onNavigate: () => void;
}) => {
  const copy = useCopy(shellCopy);
  const open = useTenant();
  const [creating, setCreating] = useState(false);
  // Another one joins the Tenant that is open, so nobody makes it elsewhere.
  const adds = tenant.id === open.tenant.id && administers(tenant.role);
  return (
    <div
      role="group"
      aria-label={tenant.label}
      className="grid gap-px border-t border-border pt-1.5 first:border-t-0 first:pt-0"
    >
      {named && (
        <p className="flex min-w-0 items-center gap-1.5 px-2 pb-0.5 pt-1 text-[11px] text-faint">
          <TenantIcon tenant={tenant} />
          <span className="min-w-0 truncate">{tenant.label}</span>
          <span className="ml-auto shrink-0">{copy.kinds[tenant.kind]}</span>
        </p>
      )}
      {orderWorkspaces(workspaces).map((workspace) => (
        <Link
          key={workspace.id}
          to="/w/$ws/tasks"
          params={{ ws: workspace.id }}
          onClick={onNavigate}
          activeProps={{ "aria-current": undefined }}
          aria-current={
            workspace.id === open.workspace?.id ? "true" : undefined
          }
          className={menuItem}
        >
          <WorkspaceIcon workspace={workspace} />
          <span className="min-w-0 flex-1 truncate">{workspace.label}</span>
          {workspace.access_mode === "restricted" && (
            <span className="shrink-0 text-[11px] text-faint">
              {workspace.is_member ? copy.restricted : copy.notJoined}
            </span>
          )}
          {workspace.id === open.workspace?.id && (
            <Check aria-hidden className="text-brand!" />
          )}
        </Link>
      ))}
      {workspaces.length === 0 && (
        <>
          <p className="px-2 py-1 text-xs text-muted-foreground">
            {copy.noWorkspaces}
          </p>
          <Link
            to="/t/$tenant/settings"
            params={{ tenant: tenant.id }}
            onClick={onNavigate}
            className={menuItem}
          >
            <Settings aria-hidden />
            {copy.settings}
          </Link>
        </>
      )}
      {adds && (
        <button
          type="button"
          className={cn(menuItem, "text-muted-foreground")}
          onClick={() => setCreating(true)}
        >
          <Plus aria-hidden />
          {copy.newWorkspace}
        </button>
      )}
      {creating && (
        <CreateWorkspaceDialog
          close={() => setCreating(false)}
          onCreated={() => {
            setCreating(false);
            onNavigate();
          }}
        />
      )}
    </div>
  );
};

/** Where the person is, and the way to every other Workspace. */
export const PlaceSwitcher = () => {
  const copy = useCopy(shellCopy);
  const { tenant, tenants, workspace } = useTenant();
  const [open, setOpen] = useState(false);
  const owner = tenants.length > 1 ? tenant.label : null;
  const name = [owner, workspace?.label ?? (owner ? null : tenant.label)]
    .filter((part) => part !== null)
    .join(" / ");
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger
        aria-label={copy.switchPlace(name)}
        className="inline-flex h-7 min-w-0 items-center gap-1.5 rounded-md px-1.5 text-xs font-medium text-foreground transition-colors duration-150 hover:bg-surface aria-expanded:bg-surface"
      >
        {workspace ? (
          <WorkspaceIcon workspace={workspace} />
        ) : (
          <TenantIcon tenant={tenant} />
        )}
        {owner && (
          <span className="max-w-40 truncate text-muted-foreground max-sm:hidden">
            {owner} <span className="text-faint">/</span>
          </span>
        )}
        <span className="max-w-[38vw] truncate md:max-w-56">
          {workspace?.label ?? tenant.label}
        </span>
        <ChevronDown aria-hidden className="size-3.5 shrink-0 text-faint" />
      </PopoverTrigger>
      <PopoverContent className="max-h-[min(70vh,520px)] w-[min(320px,calc(100vw-1.5rem))] overflow-y-auto p-1.5">
        <PlaceList onNavigate={() => setOpen(false)} />
      </PopoverContent>
    </Popover>
  );
};
