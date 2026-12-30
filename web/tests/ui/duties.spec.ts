/** What starts Tasks by itself, and who answers for it. */
import type { Locator, Page } from "@playwright/test";
import {
  advanceConsent,
  connectionId,
  duty,
  firstRun,
  member,
  minutes,
  owner,
  script,
  sharedId,
  sharedTenant,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { expect, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";

const duties = `/w/${sharedId}/duties`;
const dialog = (page: Page, name: string | RegExp) =>
  page.getByRole("dialog", { name });

test("a Duty is drafted, checked and only then enabled", async ({
  page,
  world,
}) => {
  const { scripts } = world.registries[sharedTenant];
  scripts.push(script());
  await page.goto(duties);
  await page.getByRole("button", { name: "New Duty" }).first().click();
  const form = dialog(page, "New Duty");
  await form.getByLabel("Title").fill("New papers");
  await form.getByLabel("Goal").fill("List what is new.");
  await form
    .getByLabel("What makes it act", { exact: true })
    .last()
    .selectOption("When a service calls a webhook");
  await form.getByLabel("Filter").selectOption("count-papers v1");
  const input = form.getByLabel("Input (JSON)");
  await input.fill("[]");
  await expect(form).toContainText("This is not a JSON object.");
  await expect(form.getByRole("button", { name: "Save draft" })).toBeDisabled();
  await input.fill('{ "field": "OCR" }');
  await form.getByLabel("Agents at the start").fill("2");
  await form.getByLabel("Agents at once, at the most").fill("200");
  await form.getByLabel("Limit for each Task").fill("1.5");
  await form.getByRole("button", { name: "Save draft" }).click();
  await expect(form).toBeHidden();
  const definition = {
    title: "New papers",
    goal: "List what is new.",
    input: { field: "OCR" },
    trigger: { trigger_kind: "webhook", trigger_config: {} },
    connection_id: null,
    poll_script_tool_id: null,
    filter_script_tool_id: uuid(1100),
    coalesce_by_key: false,
    initial_participants: 2,
    max_concurrency: 200,
    budget_limit_nanocredits: 1_500_000_000,
  };
  expect(world.requests).toEqual([
    { route: "POST /api/workspaces/:ws/duties", body: definition },
  ]);
  const row = page.getByRole("article");
  await expect(row).toContainText("Draft");
  await row.getByRole("button", { name: "Enable…" }).click();
  const enable = dialog(page, "Enable “New papers”");
  for (const fact of [
    "List what is new.",
    '"field": "OCR"',
    "When a service calls a webhook",
    "count-papers v1",
    "GitHub",
    "1.50 credits",
    "None of its own; only the Tenant Budget limits a month.",
  ])
    await expect(enable).toContainText(fact);
  expect(world.shelves[sharedId].duties[0].status).toBe("draft");
  await enable.getByRole("button", { name: "Enable" }).click();
  // The Requester enables what they read, not whatever the draft holds then.
  await expect.poll(() => world.requests).toHaveLength(2);
  expect(world.requests[1]).toEqual({
    route: "POST /api/workspaces/:ws/duties/:duty/enable",
    body: definition,
  });
  const sender = dialog(page, "Set up the sender");
  const address = /^https:\/\/aidash\.example\.test\/hooks\//;
  const field = (place: Locator, name: string) =>
    place.getByRole("textbox", { name });
  await expect(field(sender, "Webhook address")).toHaveValue(address);
  await expect(field(sender, "Signing secret")).toHaveValue(/^secret-/);
  const body = await field(sender, "Body of each request").inputValue();
  expect(JSON.parse(body)).toEqual({
    external_event_key: "event-1",
    payload: {},
  });
  await sender.getByRole("button", { name: "Done" }).click();
  await expect(row).toContainText("Enabled");
  await row.getByText("What it does").click();
  await expect(field(row, "Webhook address")).toHaveValue(address);
  // Nobody can look the secret up later.
  await page.reload();
  await expect(row).toContainText("Enabled");
  await expect(page.locator("body")).not.toContainText("secret-");
});

test("a poll runs one version of a Script on one Connection", async ({
  page,
  world,
}) => {
  const { scripts } = world.registries[sharedTenant];
  scripts.push(
    script(),
    script({ id: uuid(1101), version: "2", declared_effects: [] }),
  );
  await page.goto(duties);
  await page.getByRole("button", { name: "New Duty" }).first().click();
  const form = dialog(page, "New Duty");
  await form.getByLabel("Title").fill("New issues");
  await form.getByLabel("Goal").fill("Sort the new issues.");
  await form
    .getByLabel("What makes it act", { exact: true })
    .last()
    .selectOption("When a Script finds something new");
  await form
    .getByLabel("Script that looks for events")
    .selectOption("count-papers v2");
  const save = form.getByRole("button", { name: "Save draft" });
  const reads = form.getByLabel("Connection it reads");
  await save.click();
  // Without a Connection there is nothing to look at.
  await expect(reads).toBeFocused();
  expect(world.requests).toEqual([]);
  await reads.selectOption("GitHub");
  await save.click();
  await expect(form).toBeHidden();
  expect(world.requests[0].body).toMatchObject({
    trigger: { trigger_kind: "poll", trigger_config: { every_seconds: 3600 } },
    connection_id: connectionId,
    poll_script_tool_id: uuid(1101),
  });
  const row = page.getByRole("article");
  await expect(row).toContainText(
    "When count-papers v2 finds something, checked every 1 hour",
  );
  await row.getByText("What it does").click();
  await expect(row).toContainText(/Connection it reads\s*GitHub/);
});

test("a draft that changes while it is read is read again first", async ({
  page,
  world,
}) => {
  const draft = duty({ drafted_by_run_id: firstRun });
  world.shelves[sharedId].duties.push(draft);
  await page.goto(duties);
  await page.getByRole("button", { name: "Enable…" }).click();
  const enable = dialog(page, "Enable “Weekly reading list”");
  const button = enable.getByRole("button", { name: "Enable" });
  await expect(enable).toContainText("List the new papers of the week.");
  // The Agent goes on with its draft, and the page has not noticed yet.
  draft.definition = { ...draft.definition, goal: "Mail everyone the list." };
  await button.click();
  await expect(enable.getByRole("status")).toContainText(
    "This Duty changed while you were reading.",
  );
  await expect(enable).toContainText("List the new papers of the week.");
  await expect(button).toHaveCount(0);
  await expect(enable.getByRole("alert")).toHaveCount(0);
  expect(draft.status).toBe("draft");
  await enable.getByRole("button", { name: "Read the new version" }).click();
  await expect(enable).toContainText("Mail everyone the list.");
  await expect(enable).not.toContainText("List the new papers of the week.");
  await button.click();
  await expect(enable).toBeHidden();
  await expect(page.getByRole("article")).toContainText("Enabled");
  expect(world.requests.map(({ body }) => body)).toMatchObject([
    { goal: "List the new papers of the week." },
    { goal: "Mail everyone the list." },
  ]);
});

test("what an Agent drafted waits for its Requester", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(
    duty({ drafted_by_run_id: firstRun, requester_identity_id: member }),
  );
  // Aki sees the draft but does not vouch for it in Ren's place.
  await page.goto(duties);
  const row = page.getByRole("article");
  await expect(row).toContainText("An Agent drafted this.");
  await expect(row).toContainText("Requester: Ren");
  await expect(row.getByRole("button", { name: /Enable|Stop/ })).toHaveCount(0);
  signInAs(world, member);
  await page.reload();
  await expect(row.getByRole("button", { name: "Enable…" })).toBeVisible();
});

test("an administrator stops a Member's Duty, which its Requester can enable again", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(
    duty({
      status: "enabled",
      requester_identity_id: member,
      next_due_at: minutes(60 * 24 * 5 + 30),
    }),
  );
  await page.goto(duties);
  const row = page.getByRole("article");
  await expect(row).toContainText("At 0 9 * * 1 (Asia/Tokyo)");
  await expect(row).toContainText("next in 5 days");
  await row.getByRole("button", { name: "Stop" }).click();
  await expect(row).toContainText("A person stopped it.");
  await expect(row.getByRole("button", { name: /Enable|Take/ })).toHaveCount(0);
  signInAs(world, member);
  await page.reload();
  await expect(row.getByRole("button", { name: "Enable…" })).toBeVisible();
});

test("a Duty whose Requester left waits until someone takes it over", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.duties.push(
    duty({
      status: "stopped",
      stop_reason: "requester_left",
      requester_identity_id: null,
    }),
  );
  await page.goto(duties);
  const row = page.getByRole("article");
  await expect(row).toContainText("No Requester");
  await expect(row).toContainText("Its Requester left");
  await expect(row.getByRole("button", { name: "Enable…" })).toHaveCount(0);
  await row.getByRole("button", { name: "Take over…" }).click();
  const takeOver = dialog(page, "Take over “Weekly reading list”");
  await expect(takeOver).toContainText(
    "It stays stopped until you check it and enable it.",
  );
  await takeOver.getByRole("button", { name: "Take over" }).click();
  await expect(row).toContainText("Requester: You");
  await expect(row).toContainText("Its new Requester has not enabled it yet.");
  expect(shelf.duties[0]).toMatchObject({
    status: "stopped",
    requester_identity_id: owner,
  });
  await row.getByRole("button", { name: "Enable…" }).click();
  await dialog(page, /^Enable/)
    .getByRole("button", { name: "Enable" })
    .click();
  await expect(row).toContainText("Enabled");
});

test("a consent in advance has every one of its bounds", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(duty({ status: "enabled" }));
  await page.goto(duties);
  const row = page.getByRole("article");
  await row.getByText("Consents in advance (0)").click();
  await row.getByRole("button", { name: "Consent in advance…" }).click();
  const form = dialog(page, "Consent in advance");
  await expect(form.getByLabel("Host")).toBeDisabled();
  await form.getByLabel("Connection").selectOption("GitHub");
  // Only what the Connection allows is on offer; there is no "any".
  await expect(form.getByLabel("Host").getByRole("option")).toHaveText([
    "Choose…",
    "api.github.com",
  ]);
  await expect(form.getByLabel("Operation").getByRole("option")).toHaveText([
    "Choose…",
    "issues.create",
    "issues.comment",
  ]);
  await form.getByLabel("Host").selectOption("api.github.com");
  await form.getByLabel("Operation").selectOption("issues.comment");
  await form.getByLabel("Target").fill("example/*");
  const allow = form.getByRole("button", { name: "Allow until then" });
  await allow.click();
  await expect(form.getByRole("alert")).toContainText(
    "Name one exact target, without *.",
  );
  expect(world.requests).toEqual([]);
  await form.getByLabel("Target").fill("example/papers#1");
  await allow.click();
  await expect(form).toBeHidden();
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/duties/:duty/advance-consents",
      body: {
        connection_id: connectionId,
        destination: "api.github.com",
        operation: "issues.comment",
        target: "example/papers#1",
        expires_at: expect.stringMatching(/^2027-01-29T/),
      },
    },
  ]);
  await expect(row).toContainText("issues.comment example/papers#1");
});

test("only an administrator consents in advance, and an ended consent says so", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(
    duty({
      status: "enabled",
      requester_identity_id: member,
      advance_consents: [advanceConsent({ expires_at: minutes(-1) })],
    }),
  );
  signInAs(world, member);
  await page.goto(duties);
  const row = page.getByRole("article");
  await row.getByText("Consents in advance (1)").click();
  await expect(row).toContainText("Ended");
  await expect(
    row.getByRole("button", { name: "Consent in advance…" }),
  ).toHaveCount(0);
});

test("a Duty shows every part of what its Requester answers for", async ({
  page,
  world,
}) => {
  // An Agent can draft more than the form offers.
  const poll = {
    connection_id: connectionId,
    poll_script_tool_id: uuid(1100),
  };
  const clock = { expression: "0 9 * * *", time_zone: "Asia/Tokyo" };
  const { scripts } = world.registries[sharedTenant];
  scripts.push(script());
  world.shelves[sharedId].duties.push(
    duty({
      definition: {
        ...poll,
        trigger: {
          trigger_kind: "poll",
          trigger_config: { every_seconds: 7200, cron: clock },
        },
      },
    }),
    duty({
      id: uuid(1201),
      definition: { title: "Quiet", filter_script_tool_id: uuid(1100) },
      status: "stopped",
      stop_reason: "The Script was removed.",
    }),
  );
  await page.goto(duties);
  const [watch, quiet] = [0, 1].map((at) => page.getByRole("article").nth(at));
  await expect(watch).toContainText(
    "When count-papers v1 finds something, checked at 0 9 * * * (Asia/Tokyo) and at least 2 hours apart",
  );
  await quiet.getByText("What it does").click();
  await expect(quiet).toContainText(/Filter\s*count-papers v1/);
  // A reason without words of its own still shows.
  await expect(quiet).toContainText("The Script was removed.");
});

test("the history shows what each event led to", async ({ page, world }) => {
  world.shelves[sharedId].duties.push(
    duty({
      status: "enabled",
      recent_events: [
        {
          id: uuid(1250),
          external_event_key: "issue-7",
          outcome: "started",
          reason: null,
          task_id: taskId,
          received_at: minutes(-30),
        },
        {
          id: uuid(1251),
          external_event_key: "issue-8",
          outcome: "filtered",
          reason: null,
          task_id: null,
          received_at: minutes(-20),
        },
        {
          id: uuid(1252),
          external_event_key: "issue-9",
          outcome: "failed",
          reason: "The Workspace Budget is used up.",
          task_id: null,
          received_at: minutes(-10),
        },
      ],
    }),
  );
  await page.goto(duties);
  const row = page.getByRole("article");
  await row.getByText("Recent events (3)").click();
  await expect(row).toContainText("issue-8Filtered out");
  await expect(row).toContainText(
    "issue-9FailedThe Workspace Budget is used up.",
  );
  await expect(
    row.getByRole("link", { name: "Started a Task: Open the Task" }),
  ).toHaveAttribute("href", `/w/${sharedId}/tasks/${taskId}`);
});
