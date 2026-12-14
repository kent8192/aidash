import type { Snapshot, TaskPlanSnapshot } from "./api";

export type PlanDisplayState = "entries" | "warning" | "empty";

export type PlanControlPermissions = {
  canViewConfirmed: boolean;
  canStopRunningWork: boolean;
  canEditStructure: boolean;
  canEditDependencies: boolean;
  canSubmitProposals: boolean;
  canSaveDraft: boolean;
};

/** Whether the server flagged that at least one discoverable Read dependency is unconfirmed. */
export function isPlanUnconfirmed(
  snapshot?: Pick<Snapshot, "unconfirmed"> | null,
  plan?: Pick<TaskPlanSnapshot, "unconfirmed"> | null,
): boolean {
  return Boolean(snapshot?.unconfirmed || plan?.unconfirmed);
}

/** Choose whether to show entries, the unconfirmed warning in place of an empty state, or empty state. */
export function planDisplayState(
  entriesCount: number,
  unconfirmed: boolean,
): PlanDisplayState {
  if (entriesCount > 0) return "entries";
  return unconfirmed ? "warning" : "empty";
}

/** Respect the ADR 0116 / ADR 0133 control boundary while a read is partial/unconfirmed. */
export function planControlPermissions(options: {
  canWrite: boolean;
  canSave: boolean;
  unconfirmed: boolean;
}): PlanControlPermissions {
  const { canWrite, canSave, unconfirmed } = options;
  return {
    canViewConfirmed: true,
    canStopRunningWork: true,
    canEditStructure: canWrite && !unconfirmed,
    canEditDependencies: canWrite && !unconfirmed,
    canSubmitProposals: !unconfirmed,
    canSaveDraft: canSave && !unconfirmed,
  };
}
