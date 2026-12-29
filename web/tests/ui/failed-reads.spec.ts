/**
 * A list that could not be read is neither empty nor still on its way. Every
 * place that needs one says that the read failed.
 */
import type { Locator, Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import {
  advanceConsent,
  detail,
  duty,
  owner,
  plugin,
  sharedId,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";
import type { Shelf } from "../workspace-server.ts";

const at = (path: string) => `/w/${sharedId}/${path}`;
const press = (name: string) => (page: Page) =>
  page.getByRole("button", { name, exact: true }).first().click();
const inDialog = (name: string) => (page: Page) =>
  page.getByRole("dialog", { name });
const overview = (page: Page) => page.getByRole("complementary");
const candidates = (page: Page) =>
  page.getByRole("tabpanel", { name: "Candidates" });
const finished = (shelf: Shelf) =>
  shelf.tasks.push(
    detail({ status: "completed", deliverable_candidate_id: uuid(302) }),
  );

const places: {
  place: string;
  /** What the place reads. */
  read: string;
  path: string;
  prepare?: (shelf: Shelf) => void;
  open?: (page: Page) => Promise<void>;
  where: (page: Page) => Locator;
  /** What it says when the read works and finds nothing. */
  nothing: string;
}[] = [
  {
    place: "the Skills of a new Agent",
    read: "skills",
    path: at("agents"),
    open: press("New Agent"),
    where: inDialog("New Agent"),
    nothing: "This Workspace has no Skills yet.",
  },
  {
    place: "the Plugins of a new Agent",
    read: "plugins",
    path: at("agents"),
    open: press("New Agent"),
    where: inDialog("New Agent"),
    nothing: "No Plugin is enabled in this Workspace.",
  },
  {
    place: "the models of a new Agent",
    read: "models",
    path: at("agents"),
    open: press("New Agent"),
    where: inDialog("New Agent"),
    nothing: "Add a model before you create an Agent.",
  },
  {
    place: "the Connections of a new model",
    read: "connections",
    path: at("connections"),
    open: press("Add a model"),
    where: inDialog("Add a model"),
    nothing: "Connection removed",
  },
  {
    place: "the Agents that keep data of a Plugin",
    read: "agents",
    path: at("plugins"),
    prepare: ({ plugins }) =>
      plugins.push(plugin({ enabled: true, saved_by: owner })),
    open: press("Manage data: book-skills"),
    where: inDialog("Data of book-skills"),
    nothing: "No Agent uses this Plugin yet.",
  },
  {
    place: "the Artifacts that can become a Plugin",
    read: "tasks/:task/artifacts",
    path: `${at("plugins")}?task=${taskId}&artifact=${uuid(500)}&version=1`,
    prepare: ({ tasks }) => tasks.push(detail()),
    where: inDialog("Bring in a Plugin"),
    nothing: "This Task has not published a folder.",
  },
  {
    place: "what an enabled Duty could use",
    read: "connections",
    path: at("duties"),
    prepare: ({ duties }) => duties.push(duty()),
    open: press("Enable…"),
    where: (page) => page.getByRole("dialog", { name: /^Enable/ }),
    nothing: "None",
  },
  {
    place: "the Scripts that can poll for a Duty",
    read: "scripts",
    path: at("duties"),
    open: async (page) => {
      await press("New Duty")(page);
      await page
        .getByLabel("What makes it act", { exact: true })
        .last()
        .selectOption("When a Script finds something new");
    },
    where: inDialog("New Duty"),
    nothing: "There are no Scripts yet. Write one under Scripts first.",
  },
  {
    place: "the Connections that a poll can read",
    read: "connections",
    path: at("duties"),
    open: async (page) => {
      await press("New Duty")(page);
      await page
        .getByLabel("What makes it act", { exact: true })
        .last()
        .selectOption("When a Script finds something new");
    },
    where: inDialog("New Duty"),
    nothing:
      "No Connection of this Workspace works, so there is nothing to read.",
  },
  {
    place: "the Connections that a Script can call",
    read: "connections",
    path: at("scripts"),
    open: press("New Script"),
    where: inDialog("New Script"),
    nothing: "No Connection of this Workspace works.",
  },
  {
    place: "the Connections of a consent in advance",
    read: "connections",
    path: at("duties"),
    prepare: ({ duties }) =>
      duties.push(duty({ advance_consents: [advanceConsent()] })),
    open: async (page) => {
      await page.getByText("Consents in advance (1)").click();
      // The Duty names the Connection it was given, whether or not it can
      // look the name up.
      await expect(page.getByText("Not available any more")).toHaveCount(0);
      await press("Consent in advance…")(page);
    },
    where: inDialog("Consent in advance"),
    nothing:
      "No Connection of this Workspace works, so there is nothing to consent to.",
  },
  {
    place: "the Members who could own the Workspace",
    read: "members",
    path: at("settings"),
    where: (page) =>
      page.locator("section", {
        has: page.getByRole("heading", { name: "Transfer ownership" }),
      }),
    nothing: "Invite someone before you transfer ownership.",
  },
  {
    place: "the Tasks in the switcher",
    read: "tasks",
    path: at("agents"),
    open: press("Find a Task"),
    where: (page) => page.getByRole("dialog"),
    nothing: "No matching Tasks.",
  },
  {
    place: "the result of a finished Task",
    read: "tasks/:task/candidates",
    path: at(`tasks/${taskId}`),
    prepare: finished,
    where: overview,
    nothing: "Loading…",
  },
  {
    place: "the spending of a Task",
    read: "usage",
    path: at(`tasks/${taskId}`),
    prepare: finished,
    where: overview,
    nothing: "Nothing spent yet.",
  },
  {
    place: "what the Goal judge said",
    read: "tasks/:task/judgments",
    path: at(`tasks/${taskId}?view=candidates`),
    where: candidates,
    nothing: "No Agent has submitted a result yet",
  },
];

for (const { place, read, path, prepare, open, where, nothing } of places)
  test(`${place}: a failed read says so`, async ({ page, world }) => {
    const shelf = world.shelves[sharedId];
    if (read === "tasks/:task/judgments") busyTask(world);
    prepare?.(shelf);
    world.failing.add(`GET /api/workspaces/:ws/${read}`);
    await page.goto(path);
    await open?.(page);
    await expect(where(page).getByRole("alert").first()).toBeVisible();
    await expect(where(page).getByText(nothing, { exact: true })).toHaveCount(
      0,
    );
  });

test("a list that failed can be asked for again", async ({ page, world }) => {
  world.failing.add("GET /api/workspaces/:ws/skills");
  await page.goto(at("agents"));
  await press("New Agent")(page);
  const form = inDialog("New Agent")(page);
  const retry = form.getByRole("button", { name: "Retry" });
  await expect(retry).toBeVisible();
  world.failing.clear();
  await retry.click();
  await expect(form).toContainText("This Workspace has no Skills yet.");
});

test("a failure stays put while an open screen asks again by itself", async ({
  page,
  world,
}) => {
  busyTask(world);
  world.failing.add("GET /api/workspaces/:ws/tasks/:task/judgments");
  await page.goto(at(`tasks/${taskId}?view=candidates`));
  const alert = candidates(page).getByRole("alert");
  await expect(alert).toBeVisible();
  const shown = await alert.elementHandle();
  await catchUp(page);
  // Replacing the element would make a screen reader announce it once more.
  expect(await shown?.evaluate((element) => element.isConnected)).toBe(true);
  world.failing.clear();
  await catchUp(page);
  await expect(alert).toHaveCount(0);
  await expect(candidates(page)).toContainText("Being judged");
});

test("a name that cannot be looked up is not called gone", async ({
  page,
  world,
}) => {
  world.failing.add("GET /api/workspaces/:ws/models");
  await page.goto(at("agents"));
  await page.getByText("Instructions and tools").click();
  const model = page.getByRole("definition").first();
  await expect(model).toHaveText("…");
  world.failing.clear();
});
