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
  sharedTenant,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";
import type { World } from "../workspace-server.ts";

const work = (path: string) => `/w/${sharedId}/${path}`;
const setup = (path: string) => `/t/${sharedTenant}/${path}`;
const ofTenant = (list: string) => `GET /api/tenants/:tenant/${list}`;
const ofWorkspace = (list: string) => `GET /api/workspaces/:ws/${list}`;

const press = (name: string) => (page: Page) =>
  page.getByRole("button", { name, exact: true }).first().click();
/** Picks one of what the Registry can add. */
const add = (name: string) => async (page: Page) => {
  await press("Add item")(page);
  await press(name)(page);
};
const inDialog = (name: string | RegExp) => (page: Page) =>
  page.getByRole("dialog", { name });
const inScreen = (page: Page) => page.locator("#main");
/** The pane beside a Task. */
const beside = (page: Page) =>
  page.getByRole("complementary", { name: "Goal, outcomes & budget" });
const pollingDuty = async (page: Page) => {
  await press("Create Duty")(page);
  await page
    .getByLabel("Trigger type", { exact: true })
    .last()
    .selectOption("Script polling");
};

type Place = {
  /** The route it reads. */
  read: string;
  path: string;
  prepare?: (world: World) => void;
  open?: (page: Page) => Promise<void>;
  where: (page: Page) => Locator;
  /** What it says when the read works and finds nothing. */
  nothing?: string | RegExp;
};
const places: Record<string, Place> = {
  "the Inbox": {
    read: "GET /api/inbox",
    path: "/inbox",
    where: inScreen,
    nothing: "You're all caught up",
  },
  "the Tasks of a Workspace": {
    read: ofWorkspace("tasks"),
    path: work("tasks"),
    where: inScreen,
    nothing: "Launch your first Task",
  },
  "the Duties": {
    read: ofWorkspace("duties"),
    path: work("duties"),
    where: inScreen,
    nothing: "No Duties configured",
  },
  "the files": {
    read: ofWorkspace("files"),
    path: work("library"),
    where: inScreen,
    nothing: "No files uploaded yet",
  },
  "the notes": {
    read: ofWorkspace("memory/notes"),
    path: work("library?kind=memory"),
    where: inScreen,
    nothing: "No Memory notes yet",
  },
  "the Collections": {
    read: ofWorkspace("collections"),
    path: work("library?kind=collections"),
    where: inScreen,
    nothing: "No Collections yet",
  },
  "how the Runs are doing": {
    read: ofWorkspace("monitoring"),
    path: work("monitoring"),
    where: inScreen,
    nothing: "Nothing looks wrong right now",
  },
  "one kind of the Registry": {
    read: ofTenant("skills"),
    path: setup("registry?kind=skills"),
    where: inScreen,
    nothing: "Skills: none yet",
  },
  "the spending of a month": {
    read: ofWorkspace("usage"),
    path: setup("spending"),
    where: inScreen,
    nothing: "No Task usage recorded this month.",
  },
  "the members": {
    read: ofTenant("members"),
    path: setup("settings"),
    where: inScreen,
    nothing: "Aki (you)",
  },
  "the Skills of a new Agent": {
    read: ofTenant("skills"),
    path: setup("registry"),
    open: add("Create Agent"),
    where: inDialog("Create Agent"),
    nothing: "No Skills exist in this Tenant yet.",
  },
  "the Plugins of a new Agent": {
    read: ofTenant("plugins"),
    path: setup("registry"),
    open: add("Create Agent"),
    where: inDialog("Create Agent"),
    nothing: "No Plugins are currently enabled in this Tenant.",
  },
  "the Connections of a new Model": {
    read: ofTenant("connections"),
    path: setup("registry"),
    open: add("Add Model"),
    where: inDialog("Add Model"),
  },
  "the Connections that a Script can call": {
    read: ofTenant("connections"),
    path: setup("registry"),
    open: add("Create Script tool"),
    where: inDialog("Create Script tool"),
    nothing: "No active Connections are available in this Tenant.",
  },
  "the Artifacts that can become a Plugin": {
    read: ofWorkspace("tasks/:task/artifacts"),
    path: setup(
      `registry?kind=plugins&workspace=${sharedId}&task=${taskId}&artifact=${uuid(500)}&version=1`,
    ),
    prepare: ({ shelves }) => shelves[sharedId].tasks.push(detail()),
    where: inDialog("Import Plugin"),
    nothing: "No folder Artifacts have been published in this Task.",
  },
  "the Agents that keep data of a Plugin": {
    read: ofTenant("agents"),
    path: setup("registry?kind=plugins"),
    prepare: ({ registries }) =>
      registries[sharedTenant].plugins.push(
        plugin({ enabled: true, saved_by: owner }),
      ),
    open: async (page) => {
      await press("book-skills")(page);
      await press("Manage storage — book-skills")(page);
    },
    where: inDialog("Plugin storage: book-skills"),
    nothing: "No Agents currently bind this Plugin.",
  },
  "what an enabled Duty could use": {
    read: ofWorkspace("connections"),
    path: work("duties"),
    prepare: ({ shelves }) => shelves[sharedId].duties.push(duty()),
    open: press("Review & enable…"),
    where: inDialog(/^Enable/),
    nothing: "None",
  },
  "the Scripts that can poll for a Duty": {
    read: ofWorkspace("scripts"),
    path: work("duties"),
    open: pollingDuty,
    where: inDialog("Create Duty"),
    nothing:
      "The Tenant Registry has no Scripts yet, so there is none that could look.",
  },
  "the Connections of a consent in advance": {
    read: ofWorkspace("connections"),
    path: work("duties"),
    prepare: ({ shelves }) =>
      shelves[sharedId].duties.push(
        duty({ advance_consents: [advanceConsent()] }),
      ),
    open: async (page) => {
      await page.getByText("Advance consents (1)").click();
      // The Duty names the Connection it was given, whether or not it can
      // look the name up.
      await expect(page.getByText("No longer available")).toHaveCount(0);
      await press("Add advance consent…")(page);
    },
    where: inDialog("Grant advance consent"),
    nothing:
      "No Connection works in this Workspace, so there is nothing to consent to.",
  },
  "the activity of a Task": {
    read: ofWorkspace("tasks/:task/timeline"),
    path: work(`tasks/${taskId}?view=activity`),
    prepare: busyTask,
    where: inScreen,
  },
  "the Artifacts of a Task": {
    read: ofWorkspace("tasks/:task/artifacts"),
    path: work(`tasks/${taskId}`),
    prepare: busyTask,
    where: beside,
    nothing: /^Nothing published yet/,
  },
  "the spending of a Task": {
    read: ofWorkspace("usage"),
    path: work(`tasks/${taskId}`),
    prepare: busyTask,
    where: beside,
    nothing: "No spend recorded yet.",
  },
};

for (const [
  place,
  { read, path, prepare, open, where, nothing },
] of Object.entries(places))
  test(`${place}: a failed read says so`, async ({ page, world }) => {
    prepare?.(world);
    world.failing.add(read);
    await page.goto(path);
    await open?.(page);
    await expect(where(page).getByRole("alert").first()).toBeVisible();
    if (nothing)
      await expect(where(page).getByText(nothing, { exact: true })).toHaveCount(
        0,
      );
    expect(world.reads.get(read), `reads of ${read}`).toBeGreaterThan(0);
  });

test("a list that failed can be asked for again", async ({ page, world }) => {
  world.failing.add(ofTenant("skills"));
  await page.goto(setup("registry"));
  await add("Create Agent")(page);
  const form = inDialog("Create Agent")(page);
  const retry = form.getByRole("button", { name: "Retry" });
  await expect(retry).toBeVisible();
  world.failing.clear();
  await retry.click();
  await expect(form.getByText(/No Skills exist/)).toBeVisible();
});

test("one kind that fails does not hide the rest of the Registry", async ({
  page,
  world,
}) => {
  world.failing.add(ofTenant("scripts"));
  await page.goto(setup("registry"));
  await expect(inScreen(page).getByRole("alert").first()).toBeVisible();
  await expect(
    inScreen(page).getByRole("heading", { name: "GPT-6.3", exact: true }),
  ).toBeVisible();
});

test("a failure stays put while an open screen asks again by itself", async ({
  page,
  world,
}) => {
  busyTask(world);
  world.failing.add(ofWorkspace("tasks/:task/candidates"));
  await page.goto(work(`tasks/${taskId}`));
  const alert = beside(page).getByRole("alert").first();
  await expect(alert).toBeVisible();
  const shown = await alert.elementHandle();
  await catchUp(page);
  // Replacing the element would make a screen reader announce it once more.
  expect(await shown?.evaluate((element) => element.isConnected)).toBe(true);
  world.failing.clear();
  await catchUp(page);
  await expect(beside(page).getByRole("alert")).toHaveCount(0);
});

test("a name that cannot be looked up is not called gone", async ({
  page,
  world,
}) => {
  world.failing.add(ofTenant("models"));
  await page.goto(setup("registry?kind=agents"));
  await press("Reader")(page);
  const row = page.getByRole("article").filter({ hasText: "Reader" });
  await expect(row.getByRole("definition").first()).toBeVisible();
  await expect(row).not.toContainText(/removed|not available/i);
});
