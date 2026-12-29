import { createContext, useContext } from "react";
import type { Workspace } from "../api/types";

type WorkspaceValue = {
  workspace: Workspace;
  /** Every Workspace this person can open. */
  workspaces: Workspace[];
  /** The signed-in person. */
  identity: string;
  owner: boolean;
};
export const WorkspaceContext = createContext<WorkspaceValue | null>(null);
/** The Workspace the address names; every screen under `/w/$ws` has one. */
export function useWorkspace(): WorkspaceValue {
  const value = useContext(WorkspaceContext);
  if (!value) throw new Error("useWorkspace needs a Workspace route");
  return value;
}
