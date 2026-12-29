import type { Page } from "@playwright/test";
import {
  duty,
  member,
  message,
  personalId,
  sharedId,
  task,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";

const settings = (ws: string) => `/w/${ws}/settings`;
const dialog = (page: Page, name: string) => page.getByRole("dialog", { name });

test("signing in comes back to the address that asked for it", async ({
  page,
  world,
}) => {
  world.session = null;
  await page.route("https://id.example.test/**", (route) =>
    route.fulfill({
      contentType: "text/html",
      body: "<title>Identity provider</title>",
    }),
  );
  await page.goto(`/w/${sharedId}/memory`);
  await expect(
    page.getByRole("heading", { name: "Sign in to Aidash" }),
  ).toBeVisible();
  await expect(page.getByText(/creates a Personal Workspace/)).toBeVisible();
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page).toHaveTitle("Identity provider");
  expect(world.requests).toEqual([
    {
      route: "POST /auth/oidc/start",
      body: { return_to: `/w/${sharedId}/memory` },
    },
  ]);
});

test("a session that ends closes everything it had open", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].tasks.push({ ...task(), goals: [], runs: [] });
  await page.goto(`/w/${sharedId}/tasks`);
  await expect(page.getByText("Compare three papers")).toBeVisible();
  world.session = null;
  await catchUp(page);
  await expect(page.getByText(/Your session ended/)).toBeVisible();
  await expect(page.getByText("Compare three papers")).toHaveCount(0);
});

test("the first visit opens the Personal Workspace, a later one the last used", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page).toHaveURL(`/w/${personalId}/tasks`);
  await page.getByRole("button", { name: "Switch Workspace: Aki" }).click();
  await page.getByRole("link", { name: /^Research/ }).click();
  await expect(page).toHaveURL(`/w/${sharedId}/tasks`);
  await expect(
    page.getByRole("button", { name: "Switch Workspace: Research" }),
  ).toBeVisible();
  await page.goto("/");
  await expect(page).toHaveURL(`/w/${sharedId}/tasks`);
});

test("switching shows one Workspace's work and none of the other's", async ({
  page,
  world,
}) => {
  world.shelves[personalId].tasks.push({
    ...task({ title: "Plan my holiday", workspace_id: personalId }),
    goals: [],
    runs: [],
  });
  world.shelves[sharedId].tasks.push({ ...task(), goals: [], runs: [] });
  await page.goto(`/w/${personalId}/tasks`);
  await expect(page.getByText("Plan my holiday")).toBeVisible();
  await expect(page.getByText("Compare three papers")).toHaveCount(0);
  await page.getByRole("button", { name: "New Task" }).first().click();
  await page.getByLabel("What should be done?").fill("Only for me");
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Switch Workspace: Aki" }).click();
  await page.getByRole("link", { name: /^Research/ }).click();
  await expect(page.getByText("Compare three papers")).toBeVisible();
  await expect(page.getByText("Plan my holiday")).toHaveCount(0);
  // A draft written in one Workspace stays there too.
  await page.getByRole("button", { name: "New Task" }).first().click();
  await expect(page.getByLabel("What should be done?")).toHaveValue("");
});

test("a new Shared Workspace starts empty, with Dreaming off", async ({
  page,
  world,
}) => {
  await page.goto(`/w/${personalId}/tasks`);
  await page.getByRole("button", { name: "Switch Workspace: Aki" }).click();
  await page.getByRole("button", { name: "New Shared Workspace" }).click();
  const form = dialog(page, "New Shared Workspace");
  await expect(form).toContainText(
    "read every Task and Artifact in it, whenever they joined",
  );
  await form.getByLabel("Name").fill("Reading group");
  await form.getByRole("button", { name: "Create Workspace" }).click();
  await expect(
    page.getByRole("button", { name: "Switch Workspace: Reading group" }),
  ).toBeVisible();
  await expect(
    page.getByText("Shared Workspace", { exact: true }),
  ).toBeVisible();
  await expect(page.getByLabel("Learn from finished Tasks")).not.toBeChecked();
  await expect(page.getByText("Aki (you)")).toBeVisible();
  expect(world.requests).toEqual([
    { route: "POST /api/workspaces", body: { label: "Reading group" } },
  ]);
  // Its Owner has to connect a model before anyone can start a Task.
  await page.getByRole("link", { name: "New Task" }).click();
  await expect(
    dialog(page, "New Task").getByText(
      /never uses a Member's own ChatGPT Plan/,
    ),
  ).toBeVisible();
});

test("a Personal Workspace is private and learns unless told not to", async ({
  page,
  world,
}) => {
  await page.goto(settings(personalId));
  await expect(
    page.getByText("Personal Workspace", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByText(/Nobody else can join a Personal Workspace/),
  ).toBeVisible();
  for (const name of [
    "Invite someone",
    "Transfer ownership",
    "Delete Workspace",
  ])
    await expect(page.getByRole("button", { name })).toHaveCount(0);
  const dreaming = page.getByLabel("Learn from finished Tasks");
  await expect(dreaming).toBeChecked();
  await dreaming.click();
  await expect(dreaming).not.toBeChecked();
  expect(world.requests).toEqual([
    {
      route: "PATCH /api/workspaces/:ws",
      body: { dreaming_enabled: false },
    },
  ]);
});

test("the Owner and the invited person both confirm what opens up", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.members = shelf.members.filter(
    (person) => person.identity_id !== member,
  );
  await page.goto(settings(sharedId));
  await page.getByRole("button", { name: "Invite someone" }).click();
  const invite = dialog(page, "Invite to this Workspace");
  await invite.getByLabel("Email address").fill("ren@example.test");
  const create = invite.getByRole("button", { name: "Create invitation" });
  await expect(create).toBeDisabled();
  await invite
    .getByLabel(
      /will read every Task and Artifact already in this Workspace, including work from before they join/,
    )
    .check();
  await create.click();
  const link = invite.getByRole("textbox", {
    name: "Send this link to the person you invited",
  });
  await expect(link).toHaveValue(/\/invitations\/invitation-\d+$/);
  const address = await link.inputValue();
  expect(world.requests.at(-1)).toEqual({
    route: "POST /api/workspaces/:ws/invitations",
    body: { email: "ren@example.test", history_disclosure_accepted: true },
  });

  world.session = world.people[member];
  await page.goto(address);
  const join = page.getByRole("button", { name: "Join Workspace" });
  await expect(join).toBeDisabled();
  await expect(
    page.getByText(/Your ChatGPT Plan and your Personal Workspace are never/),
  ).toBeVisible();
  await page
    .getByLabel(
      /reads all Tasks and Artifacts in this Workspace, including work published before they joined/,
    )
    .check();
  await join.click();
  await expect(page).toHaveURL(`/w/${sharedId}/tasks`);
  expect(world.requests.at(-1)).toEqual({
    route: "POST /api/invitations/:token/accept",
    body: { history_disclosure_accepted: true },
  });

  // It works once.
  await page.goto(address);
  await page.getByRole("checkbox").check();
  await join.click();
  await expect(page.getByRole("alert")).toContainText(
    "expired or was already used",
  );
});

test("a Member reads the settings but changes none of them", async ({
  page,
  world,
}) => {
  world.session = world.people[member];
  await page.goto(settings(sharedId));
  await expect(
    page.getByText("Only the Owner can change these settings."),
  ).toBeVisible();
  await expect(page.getByLabel("Name")).toBeDisabled();
  await expect(page.getByLabel("Learn from finished Tasks")).toBeDisabled();
  await expect(page.getByText("Ren (you)")).toBeVisible();
  for (const name of [
    "Save",
    "Invite someone",
    "Remove Ren",
    "Transfer ownership",
    "Delete Workspace",
  ])
    await expect(page.getByRole("button", { name })).toHaveCount(0);
});

test("ownership moves to a Member and leaves the old Owner a Member", async ({
  page,
  world,
}) => {
  await page.goto(settings(sharedId));
  await page.getByLabel("New Owner").selectOption("Ren");
  await page.getByRole("button", { name: "Transfer ownership" }).click();
  const confirm = dialog(page, "Transfer ownership");
  await expect(confirm).toContainText("Ren");
  await expect(confirm).toContainText("You stay as a Member.");
  await confirm.getByRole("button", { name: "Transfer ownership" }).click();
  await expect(
    page.getByText("Only the Owner can change these settings."),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Delete Workspace" }),
  ).toHaveCount(0);
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/transfer-ownership",
      body: { new_owner_identity_id: member },
    },
  ]);
});

test("removing a Member says that their Duties stop, and stops them", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(
    duty({ requester_identity_id: member, status: "enabled" }),
  );
  await page.goto(settings(sharedId));
  await page.getByRole("button", { name: "Remove Ren" }).click();
  const confirm = dialog(page, "Remove Ren");
  await expect(confirm).toContainText(
    "Duties they requested stop until someone takes them over.",
  );
  await confirm.getByRole("button", { name: "Remove Member" }).click();
  await expect(confirm).toBeHidden();
  await expect(page.getByRole("button", { name: "Remove Ren" })).toHaveCount(0);
  await page.goto(`/w/${sharedId}/duties`);
  await expect(page.getByText("Weekly reading list")).toBeVisible();
  await expect(
    page.getByRole("button", { name: /^Take over/ }).first(),
  ).toBeVisible();
});

test("deleting a Workspace takes its name, typed out", async ({
  page,
  world,
}) => {
  await page.goto(settings(sharedId));
  await page.getByRole("button", { name: "Delete Workspace" }).click();
  const confirm = dialog(page, "Delete Research");
  const remove = confirm.getByRole("button", { name: "Delete for good" });
  const typed = confirm.getByLabel("Type the Workspace name to confirm");
  await typed.fill("research");
  await expect(remove).toBeDisabled();
  await typed.fill("Research");
  await remove.click();
  await expect(page).toHaveURL(`/w/${personalId}/tasks`);
  expect(world.workspaces.map(({ id }) => id)).toEqual([personalId]);
});

test("someone who is no Member learns nothing about a Workspace", async ({
  page,
  world,
}) => {
  world.shelves[personalId].messages.push(message({ body: "A secret" }));
  world.session = world.people[member];
  await page.goto(settings(personalId));
  await expect(
    page.getByRole("heading", { name: "This Workspace is not open to you" }),
  ).toBeVisible();
  await expect(page.getByText("Aki")).toHaveCount(0);
  await page.getByRole("link", { name: "Open another Workspace" }).click();
  await expect(page).toHaveURL(`/w/${sharedId}/tasks`);
});
