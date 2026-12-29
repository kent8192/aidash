import type { Page } from "@playwright/test";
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
  taskId,
  uuid,
} from "../workspace-data.ts";
import { expect, test } from "../workspace-fixture.ts";

const duties = `/w/${sharedId}/duties`;
const dialog = (page: Page, name: string | RegExp) =>
  page.getByRole("dialog", { name });

test("a Duty is drafted, checked and only then enabled", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.scripts.push(script());
  await page.goto(duties);
  await page.getByRole("button", { name: "New Duty" }).first().click();
  const form = dialog(page, "New Duty");
  await form.getByLabel("Title").fill("New papers");
  await form.getByLabel("Goal").fill("List what is new.");
  await form
    .getByLabel("What makes it act", { exact: true })
    .last()
    .selectOption("When a service calls a webhook");
  await form.getByLabel("Filter").selectOption("count-papers");
  const input = form.getByLabel("Input (JSON)");
  await input.fill("[]");
  await expect(form).toContainText("This is not a JSON object.");
  await expect(form.getByRole("button", { name: "Save draft" })).toBeDisabled();
  await input.fill('{ "field": "OCR" }');
  await form.getByLabel("Agents at the start").fill("2");
  await form.getByLabel("Limit for each Task").fill("1.5");
  await form.getByRole("button", { name: "Save draft" }).click();
  await expect(form).toBeHidden();
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/duties",
      body: {
        title: "New papers",
        goal: "List what is new.",
        input: { field: "OCR" },
        trigger: { kind: "webhook" },
        filter_script_id: uuid(1100),
        coalesce_by_key: false,
        initial_participants: 2,
        task_budget_limit_nanocredits: 1_500_000_000,
      },
    },
  ]);
  const row = page.getByRole("article");
  await expect(row).toContainText("Draft");
  await row.getByRole("button", { name: "Enable…" }).click();
  const enable = dialog(page, "Enable “New papers”");
  for (const fact of [
    "List what is new.",
    '"field": "OCR"',
    "When a service calls a webhook",
    "count-papers",
    "GitHub",
    "1.50 credits",
    "None. Nothing limits what this Duty spends in a month.",
  ])
    await expect(enable).toContainText(fact);
  expect(shelf.duties[0].status).toBe("draft");
  await enable.getByRole("button", { name: "Enable" }).click();
  await expect(row).toContainText("Enabled");
  await row.getByText("What it does").click();
  await expect(row.getByLabel("Webhook address")).toHaveValue(
    /^https:\/\/aidash\.example\.test\/hooks\//,
  );
});

test("what an Agent drafted waits for its Requester", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(
    duty({ drafted_by_run_id: firstRun, requester_identity_id: member }),
  );
  // The Owner sees the draft but does not vouch for it in Ren's place.
  await page.goto(duties);
  const row = page.getByRole("article");
  await expect(row).toContainText("An Agent drafted this.");
  await expect(row).toContainText("Requester: Ren");
  await expect(row.getByRole("button", { name: /Enable|Stop/ })).toHaveCount(0);
  world.session = world.people[member];
  await page.reload();
  await expect(row.getByRole("button", { name: "Enable…" })).toBeVisible();
});

test("the Owner stops a Member's Duty, which its Requester can enable again", async ({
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
  await expect(row).toContainText("The Owner stopped it.");
  await expect(row.getByRole("button", { name: /Enable|Take/ })).toHaveCount(0);
  world.session = world.people[member];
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
  await expect(row).toContainText("Its Requester left this Workspace.");
  await expect(row.getByRole("button", { name: "Enable…" })).toHaveCount(0);
  await row.getByRole("button", { name: "Take over…" }).click();
  const takeOver = dialog(page, "Take over “Weekly reading list”");
  await expect(takeOver).toContainText(
    "It stays stopped until you check it and enable it.",
  );
  await takeOver.getByRole("button", { name: "Take over" }).click();
  await expect(row).toContainText("Requester: You");
  await expect(row).toContainText("Stopped");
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

test("only the Owner consents in advance, and an ended consent says so", async ({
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
  world.session = world.people[member];
  await page.goto(duties);
  const row = page.getByRole("article");
  await row.getByText("Consents in advance (1)").click();
  await expect(row).toContainText("Ended");
  await expect(
    row.getByRole("button", { name: "Consent in advance…" }),
  ).toHaveCount(0);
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
