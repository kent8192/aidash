import type { HistoryDisclosure, Model, Workspace } from "../api/types.ts";

/**
 * Only the Owner manages people, Connections, credentials, spending and
 * Dreaming. Every participant works with Tasks, files, Agents and Skills.
 */
export function isOwner(workspace: Workspace, identity: string): boolean {
  return workspace.owner_identity_id === identity;
}
/** People, ownership and deletion are managed only where others can join. */
export function managesPeople(workspace: Workspace, identity: string): boolean {
  return workspace.kind === "shared" && isOwner(workspace, identity);
}
/** A personal Plan pays only in its own person's Personal Workspace. */
export function offersPlanConnection(
  workspace: Workspace,
  identity: string,
): boolean {
  return workspace.kind === "personal" && isOwner(workspace, identity);
}
/** Models a Run here can use; a Shared Workspace never reaches for a Plan. */
export function usableModels(workspace: Workspace, models: Model[]): Model[] {
  return workspace.kind === "personal"
    ? models
    : models.filter((model) => model.source.kind !== "chatgpt_plan");
}

/** The Personal Workspace first, then Shared ones by name. */
export function orderWorkspaces(workspaces: Workspace[]): Workspace[] {
  return [...workspaces].sort((left, right) =>
    left.kind === right.kind
      ? left.label.localeCompare(right.label)
      : left.kind === "personal"
        ? -1
        : 1,
  );
}
/** Where a visit starts: the last Workspace while it is open to this person. */
export function startingWorkspace(
  workspaces: Workspace[],
  remembered: string | null,
): Workspace | null {
  return (
    workspaces.find((workspace) => workspace.id === remembered) ??
    orderWorkspaces(workspaces)[0] ??
    null
  );
}

/**
 * What both the inviting Owner and the invited person send. There is nothing
 * to send until they confirm that every earlier Task and Artifact opens up.
 */
export function historyDisclosure(accepted: boolean): HistoryDisclosure | null {
  return accepted ? { history_disclosure_accepted: true } : null;
}
