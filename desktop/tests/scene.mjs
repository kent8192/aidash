/** The Workspaces that both native desktop suites open. */
import { busyTask } from "../../web/tests/busy-task.ts";
import {
  personalTenant,
  sharedId,
  taskId,
} from "../../web/tests/workspace-data.ts";
import { answer, newWorld } from "../../web/tests/workspace-server.ts";

/** One's own Workspace, and one in a Shared Tenant with a Task under way. */
export const desktopWorld = (sharedLabel = "Research") => {
  const world = newWorld();
  busyTask(world);
  world.workspaces.find(({ id }) => id === sharedId).label = sharedLabel;
  return world;
};

const workspaceReads = [
  "members",
  "tasks",
  "approvals",
  "connections",
  "models",
  "agents",
  "files",
  "usage",
];
const taskReads = [
  "",
  "/messages",
  "/messages?view=board",
  "/claims",
  "/candidates",
  "/judgments",
  "/artifacts",
];
/** What the dashboard reads, by path, for a server that only replays it. */
export const desktopScene = () => {
  const world = desktopWorld();
  const paths = [
    "/api/session",
    "/api/tenants",
    "/api/workspaces",
    "/api/inbox",
    `/api/tenants/${personalTenant}/external-agent-profiles`,
    ...world.workspaces.flatMap(({ id }) =>
      workspaceReads.map((read) => `/api/workspaces/${id}/${read}`),
    ),
    ...taskReads.map(
      (read) => `/api/workspaces/${sharedId}/tasks/${taskId}${read}`,
    ),
  ];
  return Object.fromEntries(
    paths.map((url) => {
      const { reply } = answer(world, {
        method: "GET",
        url,
        headers: {},
        bytes: null,
      });
      if (reply.status !== 200) throw new Error(`${reply.status} for ${url}`);
      return [url, JSON.parse(reply.body)];
    }),
  );
};
