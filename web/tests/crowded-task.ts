/** The busy Task after it scaled out to hundreds of Runs. */
import { busyTask, criticId } from "./busy-task.ts";
import * as data from "./workspace-data.ts";
import type { World } from "./workspace-server.ts";

const { minutes, uuid } = data;

/** What one Run of the crowd did: a call every few minutes since it joined. */
const CALLS = 6;

/** Fills the Workspace of the Shared Tenant and returns its shelf for a test to change. */
export const crowdedTask = (world: World, count = 240) => {
  const shelf = busyTask(world);
  const [task] = shelf.tasks;
  const { agents } = world.registries[data.sharedTenant];
  agents.push(
    data.agent({ id: uuid(56), name: "Scout" }),
    data.agent({ id: uuid(57), name: "Digest" }),
  );
  task.max_concurrency = 1024;
  const crew = [uuid(56), uuid(57), data.agentId, criticId];
  for (let index = 0; index < count; index += 1) {
    const id = uuid(20_000 + index);
    const agent_id = crew[index % crew.length];
    const joined = -40 + ((index * 37) % 400) / 12;
    task.runs.push(
      data.run({
        id,
        agent_id,
        engine_kind: agent_id === criticId ? "claude_code" : "internal_model",
        phase: index % 9 === 0 ? "retired" : "running",
        last_progress_at: minutes(-0.2),
      }),
    );
    for (let call = 0; call < CALLS; call += 1) {
      const from = joined + (call * (-0.5 - joined)) / CALLS;
      const to = from + 0.4 + ((index * 13 + call * 7) % 20) / 10;
      const row = {
        id: uuid(100_000 + (index * CALLS + call) * 2),
        run_id: id,
        sequence: call * 2 + 1,
        label: "openai/gpt-6.3",
      };
      shelf.activities.push(
        data.activity({
          ...row,
          activity_kind: "dispatch_started",
          status: "running",
          started_at: minutes(from),
          finished_at: null,
        }),
      );
      if (to < 0)
        shelf.activities.push(
          data.activity({
            ...row,
            id: uuid(100_001 + (index * CALLS + call) * 2),
            sequence: row.sequence + 1,
            activity_kind: "dispatch_finished",
            status: (index + call) % 31 === 0 ? "rejected" : "succeeded",
            started_at: minutes(to),
            input_tokens: 5_000 + index * 20,
            output_tokens: 300 + index,
            source_bytes_read: index * 900,
          }),
        );
    }
    if (index % 3 === 0)
      shelf.messages.push(
        data.message({
          id: uuid(40_000 + index),
          from: id,
          board_kind: index % 2 ? "finding" : "progress",
          body: `Part ${index} is done.`,
          created_at: minutes(joined + 5),
        }),
      );
    if (index % 4 === 0) {
      shelf.artifacts.push(
        data.artifact({
          id: uuid(50_000 + index),
          name: `part-${index}.md`,
          author_run_id: id,
          created_at: minutes(-30 + (25 * index) / count),
        }),
      );
      shelf.claims.push(
        data.claim({
          id: uuid(60_000 + index),
          resource_kind: "part",
          resource_key: `part-${index}`,
          holder_run_id: id,
          initial_granted_at: minutes(-20 + (15 * index) / count),
          expires_at: minutes(-18 + (20 * index) / count),
          hard_cap_at: minutes(20),
        }),
      );
    }
  }
  return shelf;
};
