/** Tasks, everything their Runs leave behind, and what waits for people. */
import type * as Api from "../../src/api/types.ts";
import * as data from "../workspace-data.ts";
import { wakeParked } from "./budgets.ts";
import {
  found,
  here,
  mayDecide,
  newId,
  refuse,
  Reply,
  same,
  stamp,
  stream,
  wantsStream,
  workspaceRoute as ws,
  type Call,
  type Routes,
} from "./call.ts";
import { hasEnded } from "./monitoring.ts";
import type { Shelf } from "./world.ts";

const task = `${ws}/tasks/:task`;

/** The name of a Task that came without one: its request on a single line. */
const titleOf = (request: string) =>
  [...request.trim().split(/\s+/).join(" ")].slice(0, 200).join("");

function openTask(call: Call) {
  const open = here(call);
  const task = found(
    open.shelf.tasks.find(({ id }) => id === call.params.task),
  );
  return { ...open, task };
}
function summary(detail: Api.TaskDetail): Api.Task {
  const task: Partial<Api.TaskDetail> = { ...detail };
  delete task.goals;
  delete task.runs;
  return task as Api.Task;
}
function post(
  { world, params }: Call,
  shelf: Shelf,
  given: Parameters<typeof data.message>[0],
): Api.Message {
  const message = data.message({
    id: newId(world),
    workspace_id: params.ws,
    task_id: params.task,
    created_at: stamp(world),
    ...given,
  });
  shelf.messages.push(message);
  return message;
}
/** A Message that settles what its Task waits for. */
function settle(
  call: Call,
  response: Api.TaskResponse,
  said: Omit<Api.NewMessage, "response">,
): void {
  const { task, shelf, ...open } = openTask(call);
  mayDecide(call, task.requester_identity_id, open);
  if (response.kind === "continue") {
    if (task.status !== "waiting_for_human") refuse(422, "TASK_NOT_WAITING");
    const { judgment_attempts = 0, review_rounds = 0 } = response.allow;
    task.max_judgment_attempts += judgment_attempts;
    task.max_all_retired_review_rounds += review_rounds;
  } else {
    if (said.reply_to_id || said.board_kind) refuse(422, "NOT_A_PLAIN_MESSAGE");
    const asked = shelf.candidates.find(
      ({ id, status }) =>
        id === response.candidate_id && status === "needs_human_decision",
    );
    if (!asked) refuse(422, "CANDIDATE_ASKS_NOTHING");
    asked.status = "pending_judgment";
  }
  task.status = "active";
}
/** An answer to its question lets a Run go on. */
function release(call: Call, reply_to_id: string | undefined): void {
  const { task, shelf, ...open } = openTask(call);
  const question = shelf.messages.find(({ id }) => id === reply_to_id);
  const run = task.runs.find(
    ({ id, wait_reason }) =>
      wait_reason === "human_question" &&
      question?.board_kind === "question" &&
      question.author_kind === "run" &&
      question.author_id === id,
  );
  if (!run) return;
  mayDecide(call, task.requester_identity_id, open);
  Object.assign(run, { phase: "ready", wait_reason: null });
}

/** One Run of an open Task that the person may decide about. */
function decided(call: Call) {
  const { task, shelf, ...open } = openTask(call);
  mayDecide(call, task.requester_identity_id, open);
  if (!["active", "waiting_for_human"].includes(task.status))
    refuse(409, "TASK_ENDED");
  const run = found(task.runs.find(({ id }) => id === call.params.run));
  return { task, shelf, run };
}
/** Ends one Run; what it published stays, what it reserved is free. */
function endRun(call: Call, { task, shelf, run }: ReturnType<typeof decided>) {
  if (hasEnded(run)) refuse(409, "The Run has already ended");
  const at = stamp(call.world);
  Object.assign(run, {
    phase: "stopped",
    wait_reason: null,
    wait_detail: null,
  });
  for (const claim of shelf.claims)
    if (claim.holder_run_id === run.id) claim.released_at ??= at;
  task.updated_at = at;
  return at;
}

const engineOf = ({ engine }: Api.Agent): Api.EngineKind =>
  engine.kind === "internal_model" ? engine.kind : engine.harness;

const ofTask =
  <K extends "messages" | "claims" | "candidates" | "judgments" | "artifacts">(
    kind: K,
  ) =>
  (call: Call): Shelf[K] => {
    const { shelf, task } = openTask(call);
    const rows = shelf[kind] as { task_id: string }[];
    return rows.filter((row) => row.task_id === task.id) as Shelf[K];
  };
const activitiesOf = (call: Call): Api.RunActivityItem[] => {
  const { shelf, task } = openTask(call);
  return shelf.activities.filter(({ run_id }) =>
    task.runs.some(({ id }) => id === run_id),
  );
};
function boardEntry(call: Call, message: Api.Message): Api.BoardEntry {
  const { shelf } = here(call);
  const claim = shelf.claims.find(({ id }) => id === message.claim_id);
  const held =
    claim &&
    !claim.released_at &&
    Date.parse(claim.expires_at) > call.world.now;
  return {
    message,
    claim: !claim
      ? null
      : held
        ? {
            state: "held",
            holder_run_id: claim.holder_run_id,
            expires_at: claim.expires_at,
            hard_cap_at: claim.hard_cap_at,
          }
        : { state: "free" },
    artifacts: message.artifact_refs.map((ref) => {
      const versions = shelf.artifacts.filter(
        ({ id }) => id === ref.artifact_id,
      );
      return {
        ...ref,
        name: versions[0].name,
        newest_version: Math.max(...versions.map(({ version }) => version)),
      };
    }),
    replies: shelf.messages.filter(
      ({ reply_to_id }) => reply_to_id === message.id,
    ).length,
  };
}
/** What happened since the cursor: how much of each list was told already. */
function news(call: Call): Reply {
  const { task } = openTask(call);
  const messages = ofTask("messages")(call);
  const activities = activitiesOf(call);
  const [said = 0, done = 0, told = ""] = (
    call.sent.headers["last-event-id"] ?? ""
  )
    .split("/")
    .map((part, at) => (at < 2 ? Number(part) : part)) as [
    number?,
    number?,
    string?,
  ];
  const state: Api.TaskStreamState = {
    status: task.status,
    current_goal_revision: task.current_goal_revision,
    runs_updated_at: task.updated_at,
  };
  const mark = JSON.stringify([state, task.runs]);
  const changed = String(
    [...mark].reduce((sum, sign) => (sum * 31 + sign.charCodeAt(0)) | 0, 7),
  );
  return stream([
    ...messages.slice(said).map((message, at) => ({
      id: `${said + at + 1}/${done}/${told}`,
      event: "message",
      data: message,
    })),
    ...activities.slice(done).map((row, at) => ({
      id: `${messages.length}/${done + at + 1}/${told}`,
      event: "activity",
      data: row,
    })),
    ...(changed === told
      ? []
      : [
          {
            id: `${messages.length}/${activities.length}/${changed}`,
            event: "state",
            data: state,
          },
        ]),
  ]);
}

function respond(call: Call, approval: Api.Approval): Api.Approval {
  const { world, me } = call;
  const answer = call.body as Api.ApprovalResponse;
  if (approval.kind === "consent") {
    if (answer.kind !== "consent") refuse(422, "WRONG_ANSWER");
    if (approval.status !== "pending") refuse(409, "ALREADY_DECIDED");
    if (!same(answer.call, approval.call)) refuse(409, "CALL_CHANGED");
    approval.status = answer.decision === "approve" ? "approved" : "denied";
    return approval;
  }
  if (
    answer.kind !== "operation" ||
    answer.operation_id !== approval.operation_id
  )
    refuse(422, "WRONG_ANSWER");
  switch (answer.resolution) {
    case "attach_receipt": {
      const outcome = world.lookUp(answer.reference);
      if (!outcome) refuse(422, "RECEIPT_NOT_VERIFIED");
      approval.receipts.push({
        source: "person_supplied",
        reference: answer.reference,
        outcome,
        supplied_by: me,
        recorded_at: stamp(world),
      });
      approval.state = {
        succeeded: "succeeded" as const,
        failed: "failed_after_send" as const,
        not_sent: "definitely_not_sent" as const,
      }[outcome];
      return approval;
    }
    case "pick_call": {
      const chosen = [approval, approval.conflicting].find((version) =>
        same(version?.call, answer.call),
      );
      if (approval.state !== "payload_conflict" || !chosen)
        refuse(409, "CALL_CHANGED");
      Object.assign(approval, {
        call: chosen.call,
        arguments: chosen.arguments,
        conflicting: null,
        state: "consent_pending",
      });
      return approval;
    }
    case "stop":
      approval.dependent_work_stopped_at = stamp(world);
      return approval;
    default:
      // Such as a person's word that nothing was sent.
      return refuse(422, "UNKNOWN_RESOLUTION");
  }
}

export const taskRoutes: Routes = {
  [`GET ${ws}/tasks`]: (call) => here(call).shelf.tasks.map(summary),
  [`POST ${ws}/tasks`]: (call) => {
    const { world, me, params } = call;
    const { shelf, registry } = here(call);
    const { request, title, agents, input_file_ids, ...limits } =
      call.body as Api.NewTask;
    if (limits.max_concurrency < limits.initial_participants)
      refuse(422, "INVALID_LIMITS");
    for (const id of input_file_ids ?? [])
      found(shelf.files.find((file) => file.id === id));
    const workers =
      agents?.map(({ agent_id }) =>
        found(registry.agents.find(({ id }) => id === agent_id)),
      ) ?? registry.agents;
    if (workers.length === 0)
      refuse(422, "a Task needs an Agent to work on it");
    const place = { id: newId(world), workspace_id: params.ws };
    const at = stamp(world);
    const made = data.detail({
      ...place,
      ...limits,
      title: title ?? titleOf(request),
      requester_identity_id: me,
      goals: [data.goal({ text: request, agreed_by: me, created_at: at })],
      runs: Array.from({ length: limits.initial_participants }, (_, index) => {
        const agent = workers[index % workers.length];
        return data.run({
          id: newId(world),
          workspace_id: params.ws,
          task_id: place.id,
          agent_id: agent.id,
          agent_version: agent.version,
          engine_kind: engineOf(agent),
          last_progress_at: at,
        });
      }),
      created_at: at,
      updated_at: at,
    });
    shelf.tasks.push(made);
    return summary(made);
  },
  [`GET ${task}`]: (call) => openTask(call).task,
  [`PATCH ${task}`]: (call) => {
    const { task, tenant, ...open } = openTask(call);
    mayDecide(call, task.requester_identity_id, { ...open, tenant });
    Object.assign(task, call.body, { updated_at: stamp(call.world) });
    wakeParked(call.world, tenant.id);
    return summary(task);
  },
  [`POST ${task}/goal`]: (call) => {
    const { shelf, task } = openTask(call);
    const { text, expected_revision } = call.body as Api.NewGoal;
    if (task.requester_identity_id !== call.me) refuse(403, "requester_only");
    if (expected_revision !== task.current_goal_revision)
      refuse(422, "GOAL_MOVED");
    const revision = expected_revision + 1;
    const { created_at } = post(call, shelf, {
      from: call.me,
      board_kind: "goal_revised",
      body: text,
    });
    const goal = { revision, text, agreed_by: call.me, created_at };
    task.goals.push(goal);
    Object.assign(task, {
      current_goal_revision: revision,
      status: "active",
      updated_at: created_at,
    });
    return goal;
  },
  [`POST ${task}/stop`]: (call) => {
    const { task, ...open } = openTask(call);
    mayDecide(call, task.requester_identity_id, open);
    for (const run of task.runs)
      Object.assign(run, { phase: "stopped", wait_reason: null });
    Object.assign(task, { status: "stopped", updated_at: stamp(call.world) });
    return summary(task);
  },
  [`POST ${task}/runs/:run/stop`]: (call) => {
    const open = decided(call);
    // To ask for it twice changes nothing.
    if (open.run.phase !== "stopped") endRun(call, open);
    return open.task;
  },
  [`POST ${task}/runs/:run/redo`]: (call): Api.RunRedoResult => {
    const open = decided(call);
    const { task, run } = open;
    if (run.role_kind !== "participant") refuse(422, "PARTICIPANTS_ONLY");
    const last_progress_at = endRun(call, open);
    const { agent_id, agent_version, engine_kind, is_task_local_specialist } =
      run;
    const fresh = data.run({
      id: newId(call.world),
      workspace_id: call.params.ws,
      task_id: task.id,
      agent_id,
      agent_version,
      engine_kind,
      is_task_local_specialist,
      phase: "ready",
      wait_detail: "worker_slot",
      lease_holder_worker_id: null,
      lease_expires_at: null,
      last_progress_at,
    });
    task.runs.push(fresh);
    return { task, stopped_run_id: run.id, new_run_id: fresh.id };
  },
  [`POST ${task}/runs/:run/alerts/acknowledge`]: (call): Api.RunAlertAck => {
    const { shelf, run } = decided(call);
    const { kind } = call.body as Api.AcknowledgeRunAlert;
    for (const alert of shelf.alerts)
      if (alert.run_id === run.id && alert.kind === kind)
        alert.acknowledged = true;
    return { run_id: run.id, kind, acknowledged_at: stamp(call.world) };
  },
  [`GET ${task}/activities/:activity`]: (call): Api.RunActivityDetail => {
    const step = found(
      activitiesOf(call).find(({ id }) => id === call.params.activity),
    );
    const texts = here(call).shelf.stepTexts[step.id];
    return {
      activity_id: step.id,
      run_id: step.run_id,
      state: texts ? "available" : "empty",
      input_text: null,
      diff_text: null,
      output_text: null,
      input_truncated: false,
      diff_truncated: false,
      output_truncated: false,
      ...texts,
    };
  },
  [`GET ${task}/messages`]: (call) => {
    const messages = ofTask("messages")(call);
    return call.query.get("view") === "board"
      ? messages
          .filter((message) => message.board_kind)
          .map((message) => boardEntry(call, message))
      : messages;
  },
  [`POST ${task}/messages`]: (call) => {
    const { response, ...said } = call.body as Api.NewMessage;
    if (response) settle(call, response, said);
    else release(call, said.reply_to_id);
    return post(call, openTask(call).shelf, { from: call.me, ...said });
  },
  [`GET ${task}/events`]: (call) =>
    wantsStream(call) ? news(call) : ofTask("messages")(call),
  [`GET ${task}/timeline`]: (call) =>
    ({
      task: openTask(call).task,
      messages: ofTask("messages")(call),
      claims: ofTask("claims")(call),
      artifacts: ofTask("artifacts")(call),
      candidates: ofTask("candidates")(call),
      judgments: ofTask("judgments")(call),
      activities: activitiesOf(call),
    }) satisfies Api.TaskTimeline,
  [`GET ${task}/claims`]: ofTask("claims"),
  [`GET ${task}/candidates`]: ofTask("candidates"),
  [`GET ${task}/judgments`]: ofTask("judgments"),
  [`GET ${task}/artifacts`]: ofTask("artifacts"),
  [`GET ${ws}/artifacts/:artifact/versions/:version/content`]: (call) => {
    const { artifact, version } = call.params;
    const { media_type } = found(
      here(call).shelf.artifacts.find(
        (entry) => entry.id === artifact && String(entry.version) === version,
      ),
    );
    return new Reply(
      200,
      { "content-type": media_type },
      found(call.world.contents[`${artifact}@${version}`]),
    );
  },

  [`GET ${ws}/approvals`]: (call) => here(call).shelf.approvals,
  [`POST ${ws}/approvals/:approval/respond`]: (call) => {
    const { shelf, ...open } = here(call);
    const approval = found(
      shelf.approvals.find(({ id }) => id === call.params.approval),
    );
    const task = found(shelf.tasks.find(({ id }) => id === approval.task_id));
    mayDecide(call, task.requester_identity_id, open);
    return respond(call, approval);
  },
};
