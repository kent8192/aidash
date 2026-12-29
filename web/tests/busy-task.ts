/** One Task in the middle of its work, with every kind of Board entry. */
import type * as Api from "../src/api/types.ts";
import * as data from "./workspace-data.ts";
import type { World } from "./workspace-server.ts";

const { firstRun, secondRun, thirdRun, judgeRun, minutes, uuid } = data;

const at = { workspace_id: data.sharedId, task_id: data.taskId };
const claimId = uuid(201);
const ref = (id: number, version: number) => ({
  artifact_id: uuid(id),
  version,
});

/** Fills the Shared Workspace and returns its shelf for a test to change. */
export function busyTask(world: World) {
  const shelf = world.shelves[data.sharedId];
  const critic = data.agent({ id: uuid(51), name: "Critic" });
  shelf.agents.push(critic);
  const messages: Api.Message[] = [
    data.message({
      id: uuid(100),
      board_kind: "announcement",
      body: "Plan: each of us takes one paper, then we compare the evidence.",
      created_at: minutes(-50),
    }),
    data.message({
      id: uuid(101),
      from: secondRun,
      board_kind: "claim",
      claim_id: claimId,
      body: "I read paper 2.",
      created_at: minutes(-3),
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
      id: uuid(107),
      board_kind: "candidate_submitted",
      body: "Submitted: the second paper has the best evidence.",
      artifact_refs: [ref(500, 2)],
      created_at: minutes(-6),
    }),
    data.message({
      id: uuid(108),
      from: judgeRun,
      board_kind: "judge_defect",
      body: "The answer leaves out paper 1.",
      created_at: minutes(-7),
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
