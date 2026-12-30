/** What waits for one person, gathered from everything they can answer. */
import type * as Api from "../../src/api/types.ts";
import { isMember, roleIn, type Call, type Routes } from "./call.ts";
import { alertsOf } from "./monitoring.ts";
import type { Shelf, WorkspaceRow } from "./world.ts";

type Found = Omit<
  Api.InboxItem,
  "tenant_id" | "workspace_id" | "workspace_label"
>;
/** What is about no Run in particular. */
const noRun = { run_id: null, alert_kind: null };

function waitsInTask(shelf: Shelf, task: Api.TaskDetail): Found[] {
  const about = { ...noRun, task_id: task.id, task_title: task.title };
  const waits: Found[] = shelf.approvals
    .filter(
      (approval) =>
        approval.task_id === task.id &&
        (approval.kind === "consent"
          ? approval.status === "pending"
          : ["payload_conflict", "dispatched_outcome_unknown"].includes(
              approval.state,
            ) && !approval.dependent_work_stopped_at),
    )
    .map(({ id, call, created_at }) => ({
      ...about,
      id,
      kind: "consent",
      summary: `${call.operation} on ${call.target}`,
      created_at,
    }));
  if (!["active", "waiting_for_human"].includes(task.status)) return waits;
  for (const { id, candidate_id, verdict, settled_at } of shelf.judgments)
    if (
      verdict?.verdict === "needs_human_decision" &&
      shelf.candidates.some(
        (candidate) =>
          candidate.id === candidate_id &&
          candidate.task_id === task.id &&
          candidate.status === "needs_human_decision",
      )
    )
      waits.push({
        ...about,
        id,
        kind: "judge_question",
        summary: verdict.question,
        created_at: settled_at ?? task.updated_at,
      });
  for (const run of task.runs) {
    const asked = shelf.messages
      .filter(
        (message) =>
          message.board_kind === "question" &&
          message.author_kind === "run" &&
          message.author_id === run.id,
      )
      .at(-1);
    if (run.wait_reason === "human_question" && asked)
      waits.push({
        ...about,
        id: asked.id,
        kind: "judge_question",
        summary: asked.body,
        created_at: asked.created_at,
      });
  }
  const parked = task.runs.filter(
    ({ wait_reason }) => wait_reason === "budget",
  );
  if (parked.length > 0)
    waits.push({
      ...about,
      id: task.id,
      kind: "budget_exhausted",
      summary: `${parked.length} Runs wait for more Budget`,
      created_at: parked[0].last_progress_at,
    });
  if (
    task.status === "waiting_for_human" &&
    (task.started_judgment_attempts >= task.max_judgment_attempts ||
      task.all_retired_review_rounds >= task.max_all_retired_review_rounds)
  )
    waits.push({
      ...about,
      id: task.id,
      kind: "limit_reached",
      summary: "The Task used up one of its limits",
      created_at: task.updated_at,
    });
  return waits;
}

export const inboxRoutes: Routes = {
  "GET /api/inbox": ({ world, me }: Call) => {
    const items = world.workspaces
      .filter((row) => isMember(world, row, me))
      .flatMap((row: WorkspaceRow): Api.InboxItem[] => {
        const shelf = world.shelves[row.id];
        const role = roleIn(world, row.tenant_id, me) ?? "member";
        const leads = role !== "member";
        const place = {
          tenant_id: row.tenant_id,
          workspace_id: row.id,
          workspace_label: row.label,
        };
        const duties = shelf.duties
          .filter(
            ({ status, stop_reason, requester_identity_id }) =>
              (requester_identity_id === null && leads) ||
              (requester_identity_id === me &&
                (status === "draft" || stop_reason === "awaiting_review")),
          )
          .map(
            ({ id, definition, updated_at }): Api.InboxItem => ({
              ...place,
              id,
              ...noRun,
              kind: "duty_attention",
              task_id: null,
              task_title: null,
              summary: definition.title,
              created_at: updated_at,
            }),
          );
        return [
          ...shelf.tasks
            .filter((task) => leads || task.requester_identity_id === me)
            .flatMap((task) => waitsInTask(shelf, task))
            .map((item) => ({ ...item, ...place })),
          ...alertsOf(shelf, me, { role })
            .filter(({ may_act, acknowledged }) => may_act && !acknowledged)
            .map(
              ({ id, kind, detected_at, ...alert }): Api.InboxItem => ({
                ...place,
                id,
                kind: "run_alert",
                task_id: alert.task_id,
                task_title: alert.task_title,
                run_id: alert.run_id,
                alert_kind: kind,
                summary: alert.summary,
                created_at: detected_at,
              }),
            ),
          ...duties,
        ];
      });
    for (const { id: tenant_id } of world.tenants) {
      const role = roleIn(world, tenant_id, me);
      if (role === undefined || role === "member") continue;
      for (const connection of world.registries[tenant_id].connections)
        if (connection.state === "needs_reconnection")
          items.push({
            id: connection.id,
            ...noRun,
            kind: "connection_reconnect",
            tenant_id,
            workspace_id: null,
            workspace_label: null,
            task_id: null,
            task_title: null,
            summary: connection.name,
            created_at: connection.created_at,
          });
    }
    return { items, total: items.length } satisfies Api.InboxResponse;
  },
};
