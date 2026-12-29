import type {
  Approval,
  ApprovalResponse,
  ConsentApproval,
  ExactCall,
  OperationApproval,
  Task,
  Workspace,
} from "../api/types.ts";

/**
 * What a person has to settle: whether a call may be made, which of two calls
 * for one action goes on, or what became of a call that was sent.
 */
export type Decision = "consent" | "pick" | "outcome";
export function decisionOf(approval: Approval): Decision | null {
  if (approval.kind === "consent")
    return approval.status === "pending" ? "consent" : null;
  if (approval.state === "payload_conflict") return "pick";
  return isUnsettled(approval) && !approval.dependent_work_stopped_at
    ? "outcome"
    : null;
}
/** Oldest first: the Run behind it has waited longest. */
export function openApprovals(approvals: Approval[]): Approval[] {
  return approvals
    .filter((approval) => decisionOf(approval) !== null)
    .sort((left, right) => left.created_at.localeCompare(right.created_at));
}
/** How many decisions each Task waits for, by its id. */
export function decisionsByTask(
  approvals: Approval[],
): ReadonlyMap<string, number> {
  const count = new Map<string, number>();
  for (const { task_id } of openApprovals(approvals))
    count.set(task_id, (count.get(task_id) ?? 0) + 1);
  return count;
}
export function closedApprovals(approvals: Approval[]): Approval[] {
  return approvals
    .filter((approval) => decisionOf(approval) === null)
    .sort((left, right) => right.created_at.localeCompare(left.created_at));
}

/** The Requester of the Task answers, or the Owner of the Workspace. */
export function mayRespond(
  task: Pick<Task, "requester_identity_id"> | undefined,
  workspace: Workspace,
  identity: string,
): boolean {
  return [task?.requester_identity_id, workspace.owner_identity_id].includes(
    identity,
  );
}

const callFields = [
  "connection_id",
  "destination",
  "operation",
  "target",
  "arguments_sha256",
] as const satisfies readonly (keyof ExactCall)[];
/** The calls an approval puts in front of a person: one, or two to pick from. */
export function proposedCalls(approval: Approval): ExactCall[] {
  return approval.kind === "operation" && approval.conflicting
    ? [approval.call, approval.conflicting.call]
    : [approval.call];
}
/**
 * What changed since the person read the approval. An answer covers one exact
 * call, so any change voids what they were about to answer.
 */
export function changesSince(
  read: Approval,
  current: Approval,
): (keyof ExactCall)[] {
  const values = (approval: Approval, field: keyof ExactCall) =>
    JSON.stringify(proposedCalls(approval).map((call) => call[field]));
  return callFields.filter(
    (field) => values(read, field) !== values(current, field),
  );
}
/** Sends back the call the person read, so the server refuses any other. */
export function consentResponse(
  read: ConsentApproval,
  decision: "approve" | "deny",
): ApprovalResponse {
  return { kind: "consent", decision, call: read.call };
}

/** Whether nobody knows yet if the call took effect. */
export function isUnsettled(approval: Approval): boolean {
  return (
    approval.kind === "operation" &&
    approval.state === "dispatched_outcome_unknown"
  );
}
/**
 * Whether a person can still answer. Evidence settles an unknown outcome even
 * after the work that depended on it was stopped.
 */
export function isAnswerable(approval: Approval): boolean {
  return decisionOf(approval) !== null || isUnsettled(approval);
}
/**
 * The only answers about an external operation: evidence the server can check
 * at the service, the call to go on with, or an end to the work that depends
 * on it. A person's word that nothing was sent is no evidence and allows no
 * second try, so there is no way to give it here.
 */
type OperationAnswer =
  | { resolution: "attach_receipt"; reference: string }
  | { resolution: "pick_call"; call: ExactCall }
  | { resolution: "stop" };
export function operationResponse(
  approval: OperationApproval,
  answer: OperationAnswer,
): ApprovalResponse {
  return { kind: "operation", operation_id: approval.operation_id, ...answer };
}
