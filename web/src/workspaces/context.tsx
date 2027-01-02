import { createContext, useContext, useMemo, type ReactNode } from "react";
import type { Workspace } from "../api/types";
import { useTenant } from "../tenants/context";
import { administers } from "../tenants/model";

type WorkspaceValue = {
  workspace: Workspace;
  /** The signed-in person. */
  identity: string;
  /** Whether they are an Owner or an Administrator of its Tenant. */
  administers: boolean;
};
const WorkspaceContext = createContext<WorkspaceValue | null>(null);
/** The Workspace that this part of the screen is about. */
export const useWorkspace = (): WorkspaceValue => {
  const value = useContext(WorkspaceContext);
  if (!value) throw new Error("useWorkspace needs a WorkspaceProvider");
  return value;
};
export const WorkspaceProvider = ({
  workspace,
  children,
}: {
  workspace: Workspace;
  children: ReactNode;
}) => {
  const { identity } = useTenant();
  const value = useMemo(
    () => ({
      workspace,
      identity,
      administers: administers(workspace.my_tenant_role),
    }),
    [workspace, identity],
  );
  return <WorkspaceContext value={value}>{children}</WorkspaceContext>;
};
