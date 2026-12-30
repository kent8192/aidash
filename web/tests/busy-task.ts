/** One Task in the middle of its work, with every kind of Board entry. */
import type * as Api from "../src/api/types.ts";
import * as data from "./workspace-data.ts";
import type { Shelf, World } from "./workspace-server.ts";

const { firstRun, secondRun, thirdRun, judgeRun, minutes, uuid } = data;

const at = { workspace_id: data.sharedId, task_id: data.taskId };
const claimId = uuid(201);
const ref = (id: number, version: number) => ({
  artifact_id: uuid(id),
  version,
});

/** The Agent of the third Run works in Claude Code; the others in a Model. */
export const criticId = uuid(51);
const anthropic = data.connection({
  id: uuid(42),
  name: "anthropic",
  provider: "anthropic",
  account: null,
  destinations: ["api.anthropic.com"],
  operations: ["inference"],
});

type Spell = {
  /** Minutes after `NOW`; without an end it still goes on. */
  from: number;
  to?: number;
  input?: number;
  output?: number;
  /** Bytes of sources that reached the model with it. */
  bytes?: number;
  refused?: boolean;
  /** What the Run did meanwhile: the minute, what it was, and more about it. */
  steps?: [number, string, Partial<Api.RunActivityItem>?][];
};
/** What one Run logged: a pair of rows for each spell, tools in between. */
function logOf(
  run_id: string,
  harness_kind: Api.EngineKind,
  firstId: number,
  spells: Spell[],
): Api.RunActivityItem[] {
  const external = harness_kind !== "internal_model";
  const [started, finished] = external
    ? (["acp_turn_started", "acp_turn_finished"] as const)
    : (["dispatch_started", "dispatch_finished"] as const);
  const label = external ? "Claude Code" : "openai/gpt-6.3";
  const rows: Omit<
    Parameters<typeof data.activity>[0] & object,
    "id" | "sequence"
  >[] = spells.flatMap(
    ({ from, to, input, output, bytes = 0, refused, steps = [] }) => [
      {
        activity_kind: started,
        label,
        status: "running",
        started_at: minutes(from),
        finished_at: null,
        source_bytes_read: bytes,
      },
      ...steps.map(([at, label, given]) => ({
        label,
        started_at: minutes(at),
        ...given,
      })),
      ...(to === undefined
        ? []
        : [
            {
              activity_kind: finished,
              label,
              status: refused ? "rejected" : "succeeded",
              started_at: minutes(to),
              finished_at: minutes(to),
              input_tokens: input ?? null,
              output_tokens: output ?? null,
              cost_nanocredits:
                input && output ? input * 300 + output * 1500 : null,
              source_bytes_read: bytes,
            },
          ]),
    ],
  );
  return rows.map((row, index) =>
    data.activity({
      ...row,
      id: uuid(firstId + index),
      run_id,
      harness_kind,
      sequence: index + 1,
    }),
  );
}

/** Fills the Workspace of the Shared Tenant and returns its shelf for a test to change. */
export function busyTask(world: World) {
  const shelf = world.shelves[data.sharedId];
  const registry = world.registries[data.sharedTenant];
  const critic = data.agent({
    id: criticId,
    name: "Critic",
    engine: {
      kind: "external_acp",
      harness: "claude_code",
      model: null,
      connection_id: anthropic.id,
    },
  });
  registry.connections.push(anthropic);
  registry.agents.push(critic);
  const messages: Api.Message[] = [
    data.message({
      id: uuid(100),
      board_kind: "announcement",
      body: "Plan: each of us takes one paper, then we compare the evidence.",
      created_at: minutes(-50),
    }),
    data.message({
      id: uuid(102),
      from: thirdRun,
      board_kind: "finding",
      body: "Paper 3 has no control group. Its table 2 shows why.",
      artifact_refs: [ref(500, 1)],
      created_at: minutes(-25),
    }),
    data.message({
      id: uuid(103),
      from: secondRun,
      board_kind: "progress",
      body: "Pages 1 to 12 of paper 2 are done.",
      created_at: minutes(-12),
    }),
    data.message({
      id: uuid(104),
      from: thirdRun,
      board_kind: "handover",
      body: "I leave the table of sample sizes to whoever checks paper 1.",
      created_at: minutes(-11),
    }),
    data.message({
      id: uuid(105),
      from: thirdRun,
      board_kind: "question",
      body: `@${firstRun} did you check the appendix?`,
      created_at: minutes(-10),
    }),
    data.message({
      id: uuid(106),
      reply_to_id: uuid(105),
      body: "Yes, it repeats table 2.",
      created_at: minutes(-9),
    }),
    data.message({
      id: uuid(108),
      from: judgeRun,
      board_kind: "judge_defect",
      body: "The answer leaves out paper 1.",
      created_at: minutes(-7),
    }),
    data.message({
      id: uuid(107),
      board_kind: "candidate_submitted",
      body: "Submitted: the second paper has the best evidence.",
      artifact_refs: [ref(500, 2)],
      created_at: minutes(-6),
    }),
    data.message({
      id: uuid(101),
      from: secondRun,
      board_kind: "claim",
      claim_id: claimId,
      body: "I read paper 2.",
      created_at: minutes(-3),
    }),
  ];
  shelf.messages.push(...messages);
  shelf.tasks.push(
    data.detail({
      started_judgment_attempts: 2,
      runs: [
        data.run({ scratch_checkpoint_id: uuid(60) }),
        data.run({ id: secondRun }),
        data.run({
          id: thirdRun,
          agent_id: critic.id,
          engine_kind: "claude_code",
          scratch_checkpoint_id: uuid(61),
          scratch_gap_detected: true,
        }),
        data.run({ id: judgeRun, role_kind: "goal_judge" }),
      ],
    }),
  );
  shelf.claims.push(
    data.claim({
      id: claimId,
      holder_run_id: secondRun,
      initial_granted_at: minutes(-3),
      expires_at: minutes(4),
      hard_cap_at: minutes(27),
      waiting_run_ids: [thirdRun, firstRun],
    }),
    data.claim({
      id: uuid(202),
      resource_key: "paper-1.pdf",
      holder_run_id: firstRun,
      initial_granted_at: minutes(-28),
      expires_at: minutes(2),
      hard_cap_at: minutes(2),
    }),
  );
  shelf.artifacts.push(
    data.artifact(),
    data.artifact({
      version: 2,
      sha256: data.digest("1"),
      created_at: minutes(-8),
    }),
    data.artifact({
      id: uuid(501),
      name: "book-skills",
      version: 1,
      media_type: "inode/directory",
      sha256: data.digest("2"),
      files_manifest: [
        {
          path: "plugin.json",
          sha256: data.digest("3"),
          size_bytes: 300,
        },
      ],
      created_at: minutes(-15),
    }),
  );
  world.contents[`${uuid(500)}@1`] = "# Comparison\n\nA first draft.\n";
  world.contents[`${uuid(500)}@2`] =
    "# Comparison\n\nThe second paper has the best evidence.\n";
  shelf.candidates.push(
    data.candidate({
      id: uuid(300),
      answer_text: "Paper 3 has the best evidence.",
      status: "defect_reported",
      created_at: minutes(-20),
    }),
    data.candidate({
      id: uuid(301),
      answer_text: "Paper 2, but I have not read paper 1 yet.",
      status: "superseded",
      created_at: minutes(-14),
    }),
    data.candidate({
      id: uuid(302),
      artifact_versions: [ref(500, 2)],
      created_at: minutes(-6),
    }),
    data.candidate({
      id: uuid(303),
      submitter_run_id: secondRun,
      answer_text: "Paper 2, and here is why.",
      status: "queued",
      created_at: minutes(-5),
    }),
  );
  shelf.judgments.push(
    data.judgment({
      candidate_id: uuid(300),
      verdict: {
        verdict: "defect_reported",
        defects: [
          {
            unmet_condition: "Compare all three papers.",
            affected: { in: "artifact", version: ref(500, 1) },
            reproduction: "Search comparison.md for paper 1: it is not there.",
            correction: "Add paper 1 to the comparison.",
          },
        ],
      },
    }),
    data.judgment({
      id: uuid(401),
      candidate_id: uuid(302),
      number: 2,
      state: "investigating",
      dispatches: 1,
      verdict: null,
      started_at: minutes(-5),
      settled_at: null,
    }),
  );
  shelf.activities.push(
    ...logOf(firstRun, "internal_model", 2100, [
      { from: -59.8, to: -58.6, input: 4_200, output: 380 },
      { from: -58.4, to: -57.1, input: 5_100, output: 620, bytes: 48_000 },
      { from: -51.6, to: -50.2, input: 9_800, output: 510 },
      {
        from: -27.8,
        to: -24.2,
        input: 38_000,
        output: 2_400,
        bytes: 480_000,
        steps: [
          [-27.2, "file_read papers/paper-1.pdf"],
          [-25.8, "file_read papers/paper-1.pdf"],
        ],
      },
      { from: -23.4, to: -20.4, input: 41_500, output: 3_100 },
      { from: -15.6, to: -14.1, input: 44_000, output: 900, refused: true },
      { from: -9.7, to: -9.1, input: 45_200, output: 140 },
      { from: -8.8, to: -8.1, input: 46_900, output: 1_700, bytes: 12_000 },
      { from: -6.8, to: -6.1, input: 48_300, output: 420 },
      { from: -1.4 },
    ]),
    ...logOf(secondRun, "internal_model", 2200, [
      { from: -59.6, to: -58.1, input: 4_200, output: 410 },
      { from: -48, to: -45.5, input: 16_700, output: 800, bytes: 210_000 },
      { from: -18.2, to: -15.4, input: 29_000, output: 1_900, bytes: 350_000 },
      { from: -13.4, to: -12.2, input: 31_000, output: 260 },
      { from: -5.9, to: -5.2, input: 33_800, output: 740 },
      { from: -2.8, to: -1.1, input: 35_100, output: 610, bytes: 90_000 },
    ]),
    ...logOf(thirdRun, "claude_code", 2300, [
      {
        from: -31,
        to: -25.2,
        input: 61_000,
        output: 5_200,
        bytes: 620_000,
        steps: [
          [-30.4, "Read papers/paper-3.pdf"],
          [
            -28.6,
            "Grep “control group”",
            {
              finished_at: minutes(-28.4),
              payload: {
                toolCallId: "grep-1",
                arguments: { query: "control group", path: "papers" },
                result: { matches: 3 },
              },
            },
          ],
          [-26.1, "aidash board_post"],
        ],
      },
      {
        from: -12.6,
        to: -10.1,
        input: 66_000,
        output: 1_100,
        steps: [[-11.2, "aidash board_post"]],
      },
      {
        from: -0.8,
        steps: [
          [
            -0.4,
            "Read papers/paper-1.pdf",
            {
              status: "in_progress",
              finished_at: null,
              payload: { toolCallId: "read-1", path: "papers/paper-1.pdf" },
            },
          ],
        ],
      },
    ]),
    ...logOf(judgeRun, "internal_model", 2400, [
      { from: -8.9, to: -8.1, input: 12_000, output: 700, bytes: 1_200 },
      { from: -4.9, to: -3.2, input: 13_400, output: 520, bytes: 1_300 },
      { from: -2.1 },
    ]),
  );
  shelf.usage.tasks.push({
    ...data.allowance({
      limit_nanocredits: 4_000_000_000,
      spent_nanocredits: 1_250_000_000,
      reserved_nanocredits: 40_000_000,
      judge_headroom_nanocredits: 400_000_000,
    }),
    task_id: at.task_id,
    title: data.task().title,
  });
  shelf.usage.attempts.push(
    data.attempt(),
    data.attempt({
      attempt_id: uuid(1301),
      run_id: judgeRun,
      purpose: "judgment",
      state: "dispatched",
      actual_nanocredits: null,
      created_at: minutes(-4),
      settled_at: null,
    }),
  );
  return shelf;
}

/** Fills the Task up to so many Runs that take part, all by the first Agent. */
export function addRuns(shelf: Shelf, count: number): void {
  const { runs } = shelf.tasks[0];
  const here = runs.filter(({ role_kind }) => role_kind === "participant");
  for (let index = here.length; index < count; index += 1)
    runs.push(data.run({ id: uuid(20_000 + index) }));
}

/** The same Task a minute ago, when the Goal judge accepted a submission. */
export function endTask(shelf: Shelf): void {
  const [task] = shelf.tasks;
  const accepted = uuid(302);
  shelf.judgments[1] = data.judgment({
    id: uuid(401),
    candidate_id: accepted,
    number: 2,
    dispatches: 4,
    started_at: minutes(-5),
    settled_at: minutes(-1),
    verdict: { verdict: "accepted", reason: "It compares all three papers." },
  });
  shelf.candidates[2].status = "accepted";
  Object.assign(task, {
    status: "completed",
    deliverable_candidate_id: accepted,
    updated_at: minutes(-1),
  });
  for (const run of task.runs)
    run.phase = run.role_kind === "goal_judge" ? "completed" : "stopped";
  shelf.activities = shelf.activities.filter(
    ({ started_at }) => started_at <= minutes(-1),
  );
}
