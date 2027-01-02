import type {
  Approval,
  ApprovalResponse,
  ConsentApproval,
  ExactCall,
  OperationApproval,
  Task,
  Workspace,
} from "../api/types.ts";
import { answersFor } from "../workspaces/model.ts";

/**
 * What a person has to settle: whether a call may be made, which of two calls
 * for one action goes on, or what became of a call that was sent.
 */
export type Decision = "consent" | "pick" | "outcome";
export const decisionOf = (approval: Approval): Decision | null => {
  if (approval.kind === "consent")
    return approval.status === "pending" ? "consent" : null;
  if (approval.state === "payload_conflict") return "pick";
  return isUnsettled(approval) && !approval.dependent_work_stopped_at
    ? "outcome"
    : null;
};
/** Oldest first: the Run behind it has waited longest. */
export const openApprovals = (approvals: Approval[]): Approval[] => {
  return approvals
    .filter((approval) => decisionOf(approval) !== null)
    .sort((left, right) => left.created_at.localeCompare(right.created_at));
};
/** How many decisions each Task waits for, by its id. */
export const decisionsByTask = (
  approvals: Approval[],
): ReadonlyMap<string, number> => {
  const count = new Map<string, number>();
  for (const { task_id } of openApprovals(approvals))
    count.set(task_id, (count.get(task_id) ?? 0) + 1);
  return count;
};
export const closedApprovals = (approvals: Approval[]): Approval[] => {
  return approvals
    .filter((approval) => decisionOf(approval) === null)
    .sort((left, right) => right.created_at.localeCompare(left.created_at));
};

/** The Requester of the Task answers, or an administrator of the Tenant. */
export const mayRespond = (
  task: Pick<Task, "requester_identity_id"> | undefined,
  workspace: Workspace,
  identity: string,
): boolean => {
  return answersFor(task?.requester_identity_id, workspace, identity);
};

const callFields = [
  "connection_id",
  "destination",
  "operation",
  "target",
  "arguments_sha256",
] as const satisfies readonly (keyof ExactCall)[];
/** The calls an approval puts in front of a person: one, or two to pick from. */
export const proposedCalls = (approval: Approval): ExactCall[] => {
  return approval.kind === "operation" && approval.conflicting
    ? [approval.call, approval.conflicting.call]
    : [approval.call];
};
/**
 * What changed since the person read the approval. An answer covers one exact
 * call, so any change voids what they were about to answer.
 */
export const changesSince = (
  read: Approval,
  current: Approval,
): (keyof ExactCall)[] => {
  const values = (approval: Approval, field: keyof ExactCall) =>
    JSON.stringify(proposedCalls(approval).map((call) => call[field]));
  return callFields.filter(
    (field) => values(read, field) !== values(current, field),
  );
};
/** Sends back the call the person read, so the server refuses any other. */
export const consentResponse = (
  read: ConsentApproval,
  decision: "approve" | "deny",
): ApprovalResponse => {
  return { kind: "consent", decision, call: read.call };
};

/** Whether nobody knows yet if the call took effect. */
export const isUnsettled = (approval: Approval): boolean => {
  return (
    approval.kind === "operation" &&
    approval.state === "dispatched_outcome_unknown"
  );
};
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
export const operationResponse = (
  approval: OperationApproval,
  answer: OperationAnswer,
): ApprovalResponse => {
  return { kind: "operation", operation_id: approval.operation_id, ...answer };
};
