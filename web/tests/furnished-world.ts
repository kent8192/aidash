/** At least one of everything that a screen can show. */
import type * as Api from "../src/api/types.ts";
import { busyTask } from "./busy-task.ts";
import { measure } from "./watched-task.ts";
import * as data from "./workspace-data.ts";
import { newShelf, newWorld, type World } from "./workspace-server.ts";

const { minutes, uuid } = data;
const { sharedId, sharedTenant, taskId } = data;

/** A Restricted Workspace that nobody but Ren was added to. */
export const restrictedId = uuid(14);
export const invitationToken = "fixture-invitation";

/** A turn of the Tenant Configurator with a call, a change and a card. */
function configured(world: World): Api.ConfiguratorSessionDetail {
  const session = data.configuratorSession({ updated_at: minutes(-100) });
  const said = {
    session_id: session.id,
    tool_calls: [],
    diffs: [],
    action_cards: [],
  };
  const call = "call-1";
  world.registries[sharedTenant].skills.push(data.skill());
  return {
    session,
    messages: [
      {
        ...said,
        id: uuid(1410),
        sequence: 1,
        author_kind: "person",
        author_id: data.owner,
        body: "Add a Skill for citing sources and give it to Reader.",
        created_at: minutes(-101),
      },
      {
        ...said,
        id: uuid(1411),
        sequence: 2,
        author_kind: "configurator",
        author_id: null,
        body: "I added the Skill **cite-sources** and gave it to Reader.",
        tool_calls: [
          {
            id: call,
            name: "skill_upsert",
            arguments: { name: "cite-sources" },
            result: { id: uuid(55), version: "1" },
            status: "succeeded",
            started_at: minutes(-101),
            finished_at: minutes(-100.9),
          },
        ],
        diffs: [
          {
            tool_call_id: call,
            change: "created",
            target_kind: "skill",
            target_id: uuid(55),
            label: "cite-sources",
            fields: [
              {
                field: "instructions",
                before: null,
                after: "Name the author, the year and the page.",
              },
            ],
          },
        ],
        action_cards: [
          {
            kind: "secret_input",
            connection_id: data.connectionId,
            name: "GitHub",
            provider: "github",
            suggested_hosts: ["api.github.com"],
          },
        ],
        created_at: minutes(-100),
      },
    ],
  };
}

export function furnishedWorld(): World {
  const world = newWorld();
  const shelf = busyTask(world);
  measure(shelf);
  const registry = world.registries[sharedTenant];
  Object.assign(world.tenants.find(({ id }) => id === sharedTenant) ?? {}, {
    monthly_budget_nanocredits: 40_000_000_000,
  });
  Object.assign(world.workspaces.find(({ id }) => id === sharedId) ?? {}, {
    monthly_budget_nanocredits: 10_000_000_000,
    dreaming_enabled: true,
  });
  world.workspaces.push(
    data.workspace({
      id: restrictedId,
      slug: "peer-review",
      label: "Peer review",
      access_mode: "restricted",
    }),
  );
  world.shelves[restrictedId] = newShelf({ joined: [data.member] });

  const done = { status: "completed", updated_at: minutes(-2000) } as const;
  shelf.tasks.push(
    data.detail({ id: uuid(21), title: "Check the figures", ...done }),
    data.detail({ id: uuid(22), title: "Collect the sources", ...done }),
  );
  shelf.approvals.push(data.consent(), data.operation());
  shelf.notes.push(
    data.note(),
    data.note({
      id: uuid(801),
      title: "Sample sizes",
      body: "Paper 2 has 1,200 participants.",
      tags: ["papers", "numbers"],
      source: { kind: "task", id: taskId, version: 1 },
      updated_by_kind: "dreaming",
    }),
  );
  shelf.files.push(
    data.file(),
    data.file({ id: uuid(601), path: "notes.md", media_type: "text/markdown" }),
  );
  world.contents[`${uuid(601)}@1`] = "# Notes\n\nRead paper 1 first.\n";
  shelf.collections.push(data.collection());
  shelf.records.push(
    data.record(),
    data.record({ id: uuid(1011), data: { title: "Paper 2", year: 2025 } }),
  );
  shelf.duties.push(
    data.duty({ status: "enabled", next_due_at: minutes(3_000) }),
    data.duty({ id: uuid(1201), definition: { title: "Answer mentions" } }),
  );
  shelf.usage = {
    ...shelf.usage,
    tasks: [
      {
        task_id: taskId,
        title: "Compare three papers",
        ...data.allowance({ limit_nanocredits: 4_000_000_000 }),
      },
    ],
    attempts: [
      data.attempt(),
      data.attempt({
        attempt_id: uuid(1301),
        run_id: data.secondRun,
        state: "unknown",
        actual_nanocredits: null,
        settled_at: null,
      }),
    ],
  };

  registry.connections.push(
    data.connection({
      id: uuid(43),
      name: "slack",
      provider: "slack",
      state: "needs_reconnection",
      destinations: ["slack.com"],
      operations: ["chat.postMessage"],
      workspace_scope: { kind: "selected", workspace_ids: [sharedId] },
    }),
  );
  registry.plugins.push(data.plugin());
  registry.scripts.push(data.script());
  registry.sessions.push(configured(world));
  world.invitations[invitationToken] = {
    tenant: sharedTenant,
    inviter: data.owner,
    role: "member",
    workspace_ids: [sharedId],
    expires_at: minutes(60 * 24 * 7),
    used: false,
  };
  return world;
}
