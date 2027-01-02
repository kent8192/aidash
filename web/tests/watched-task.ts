/** The busy Task with Runs that look stuck, and six hours of what they did. */
import type * as Api from "../src/api/types.ts";
import { busyTask } from "./busy-task.ts";
import * as data from "./workspace-data.ts";
import type { Shelf, World } from "./workspace-server.ts";

const { firstRun, secondRun, thirdRun, judgeRun, minutes, uuid } = data;

/** The steps of the Critic whose texts the server keeps, or no longer does. */
export const steps = {
  tests: uuid(2501),
  edit: uuid(2502),
  expired: uuid(2503),
  withdrawn: uuid(2504),
};
const alertId = (number: number) => uuid(2600 + number);

const alert = (given: Partial<Api.RunAlert>): Api.RunAlert => ({
  id: alertId(1),
  kind: "consecutive_tool_failures",
  task_id: data.taskId,
  task_title: data.task().title,
  run_id: thirdRun,
  role_kind: "participant",
  agent_id: data.agentId,
  agent_version: "1",
  engine_kind: "internal_model",
  started_at: minutes(-9),
  detected_at: minutes(-4),
  subject: null,
  streak_count: null,
  summary: "",
  acknowledged: false,
  may_act: true,
  ...given,
});

/** What the Critic did after its last reading, one call of every kind. */
const lastSteps = (): Api.RunActivityItem[] => {
  const step = (
    id: string,
    from: number,
    label: string,
    given: Partial<Api.RunActivityItem>,
  ) =>
    data.activity({
      id,
      run_id: thirdRun,
      harness_kind: "claude_code",
      label,
      started_at: minutes(from),
      finished_at: minutes(from + 0.02),
      ...given,
    });
  return [
    step(steps.tests, -0.7, "Bash", {
      status: "failed",
      payload: {
        toolCallId: "bash-1",
        tool_name: "Bash",
        kind: "execute",
        description: "Run the unit tests",
        command_preview: "cargo test -p runtime",
        exit_code: 1,
        has_content: true,
      },
    }),
    step(steps.edit, -0.66, "Edit src/runtime.rs", {
      payload: {
        toolCallId: "edit-1",
        tool_name: "Edit",
        kind: "edit",
        path: "src/runtime.rs",
        added_lines: 2,
        removed_lines: 1,
        has_content: true,
      },
    }),
    step(steps.expired, -0.62, "Bash", {
      payload: {
        toolCallId: "bash-2",
        tool_name: "Bash",
        kind: "execute",
        command_preview: "ls papers",
        exit_code: 0,
        has_content: true,
      },
    }),
    step(steps.withdrawn, -0.58, "Read", {
      payload: {
        toolCallId: "read-9",
        tool_name: "Read",
        kind: "read",
        path: "papers/paper-9.pdf",
        has_content: true,
      },
    }),
    // Older rows say nothing about the command.
    step(uuid(2505), -0.54, "shell", { payload: { tool_call_id: "old-1" } }),
    step(uuid(2506), -0.5, "memory_lookup", {
      payload: {
        tool_call_id: "memory-1",
        tool_name: "memory_lookup",
        query: "control groups",
        note_count: 3,
        has_content: true,
      },
    }),
  ];
};

/** Six hours in which the Critic gets slower, then stalls. */
export const measure = (shelf: Shelf): void => {
  const { measured } = shelf;
  measured.recordedFrom = minutes(-14 * 24 * 60);
  measured.spells = [
    { run: firstRun, state: "ready", from: minutes(-338), to: minutes(-331) },
    { run: firstRun, state: "running", from: minutes(-331) },
    { run: secondRun, state: "ready", from: minutes(-338), to: minutes(-312) },
    {
      run: secondRun,
      state: "running",
      from: minutes(-312),
      to: minutes(-141),
    },
    { run: secondRun, state: "waiting", from: minutes(-141) },
    { run: thirdRun, state: "running", from: minutes(-301), to: minutes(-72) },
    { run: thirdRun, state: "stalled", from: minutes(-72), to: minutes(-31) },
    { run: thirdRun, state: "running", from: minutes(-31) },
    { run: judgeRun, state: "running", from: minutes(-22) },
  ];
  const runs = [firstRun, secondRun, thirdRun];
  for (let at = 0; at < 160; at += 1) {
    const offset = -330 + at * 2;
    const run = runs[at % runs.length];
    // For an hour no model was asked.
    if (offset > -250 && offset < -190) continue;
    const isPeak = run === thirdRun && offset > -90 && offset < -60;
    const wave = 1 + Math.sin(at / 9) / 2;
    measured.replies.push({
      run,
      at: minutes(offset),
      ms: Math.round((isPeak ? 96_000 : 9_000 + (at % 7) * 2_400) * wave),
    });
    const input = Math.round((isPeak ? 90_000 : 14_000 + at * 90) * wave);
    const output = Math.round(input / 9);
    measured.usage.push({
      run,
      at: minutes(offset),
      input,
      output,
      nanocredits: input * 300 + output * 1500,
      ...(at === 35 ? { unknown: 1, included: 2 } : {}),
    });
    measured.calls.push({
      run,
      at: minutes(offset),
      tool: ["Read", "Bash", "message_post", "apply_patch"][at % 4],
      failed: (at % 4 === 1 && at % 3 === 2) || at % 28 === 3,
    });
  }
  // One reply alone, with nothing measured around it.
  measured.replies.push({ run: firstRun, at: minutes(-218), ms: 31_000 });
};

/** Fills the Workspace of the Shared Tenant and returns its shelf. */
export const watchedTask = (world: World): Shelf => {
  const shelf = busyTask(world);
  const { runs } = shelf.tasks[0];
  Object.assign(runs[0], { wait_detail: "model_reply" });
  Object.assign(runs[1], {
    phase: "waiting_for_operation",
    wait_reason: "external_operation",
    wait_detail: "retry_backoff",
  });
  const last = shelf.activities.filter(({ run_id }) => run_id === thirdRun);
  // The turn that goes on stays the last thing that began.
  const running = last.at(-1)!;
  const before = lastSteps();
  for (const [index, step] of before.entries())
    step.sequence = running.sequence + index;
  running.sequence += before.length;
  shelf.activities.splice(shelf.activities.indexOf(running), 0, ...before);
  shelf.stepTexts = {
    [steps.tests]: {
      input_text: "cargo test -p runtime",
      output_text:
        "running 2 tests\ntest keeps_order ... FAILED\n… [truncated 9000 bytes] …\ntest result: FAILED. 1 passed; 1 failed\n",
      output_truncated: true,
    },
    [steps.edit]: {
      input_text: "src/runtime.rs",
      diff_text:
        "--- a/src/runtime.rs\n+++ b/src/runtime.rs\n@@ -1,3 +1,4 @@\n fn order() {\n-    sort();\n+    sort_by_time();\n+    dedup();\n }\n",
    },
    [steps.expired]: { state: "expired" },
    [steps.withdrawn]: { state: "withdrawn" },
  };
  const agent_id = runs[2].agent_id;
  shelf.alerts = [
    alert({
      agent_id,
      engine_kind: "claude_code",
      subject: "Bash",
      streak_count: 4,
      summary: "4 tool calls in a row failed. The last was Bash.",
    }),
    alert({
      id: alertId(2),
      kind: "waiting_overdue",
      run_id: secondRun,
      started_at: minutes(-141),
      detected_at: minutes(-136),
      subject: "external_operation",
      summary: "The Run has waited 5 minutes for an external operation.",
    }),
    alert({
      id: alertId(3),
      kind: "run_stalled",
      run_id: judgeRun,
      role_kind: "goal_judge",
      started_at: minutes(-22),
      detected_at: minutes(-7),
      summary: "The Run has made no progress for 15 minutes.",
    }),
  ];
  measure(shelf);
  return shelf;
};
