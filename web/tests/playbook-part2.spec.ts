import { test, expect, type Page } from "@playwright/test";
import type { Snapshot } from "../src/topology/api";
import { setup } from "./collaboration-fixture";

const playbookDoc = () => ({
  description: "Turn the books in the Thread into Skills.",
  inputs: [{ name: "books", description: "The PDF files, one per book." }],
  goal_example: "Every book has a Skill.",
  tasks: [
    {
      id: "write",
      deliverable: "One Skill per book.",
      completion_criteria: "Every book has a Skill.",
      dependencies: [],
      topology: {
        participants: [
          { id: "writer", kind: "agent", ref: "researcher", why: "Writes" },
          { id: "checker", kind: "agent", ref: "researcher", why: "Checks" },
        ],
        shape: { chain: ["writer", "checker"], why: "Check after writing" },
        threads: [
          {
            id: "handover",
            participants: ["writer", "checker"],
            writers: ["writer", "checker"],
            ask: [],
            pass: [["writer", "checker"]],
            why: "Hand the Skill to the check",
          },
        ],
        entry_points: ["writer"],
        exit_points: ["checker"],
        why_entry_exit: "Work leaves after the check",
        load_balancing: [],
      },
    },
  ],
});

const books = { id: "books", version: "1.0.0", name: "Books to Skills" };

const plan = () => ({
  use: "adapted",
  items: [books],
  departures: [
    {
      key: "seat_replaced:write/writer",
      playbook: { id: "books", version: "1.0.0" },
      description: "The writer seat now recommends reviewer.",
      reason: "The recommended Agent is not approved here.",
    },
    {
      key: "seat_filled:write/checker",
      playbook: { id: "books", version: "1.0.0" },
      description: "checker filled by researcher.",
      seat: { kind: "agent", ref: "researcher" },
    },
    {
      key: "task_left_out:themes",
      playbook: { id: "books", version: "1.0.0" },
      description: "Themes will not run.",
      status: "left_out",
    },
    {
      key: "task_not_started:verify",
      playbook: { id: "books", version: "1.0.0" },
      description: "Verify waits for the check.",
      status: "not_started",
    },
  ],
});

const taskPlan = () => ({
  plan: {
    revision: 3,
    entries: {
      write: {
        execution: "running",
        task: {
          id: "write",
          deliverable: "One Skill per book.",
          completion_criteria: "Every book has a Skill.",
          dependencies: [],
        },
      },
    },
  },
  proposals: [],
  observations: [],
  results: [],
  playbooks: plan(),
});

const snapshot: Snapshot = {
  conducted: true,
  conductor: {
    state: "awake",
    model: null,
    cost_nanocredits: 0,
    goal: { goal: "Turn books into Skills" },
  },
  participants: [],
  topology: null,
  can_write: true,
  task_plan: taskPlan() as unknown as Snapshot["task_plan"],
};

async function open(page: Page, initial: Snapshot = snapshot) {
  await setup(page, {
    subject: true,
    locale: "en-US",
    threadCard: { card_number: 17, conducted: true },
  });
  await page.route("**/api/threads/thread-one/topology", (route) =>
    route.fulfill({ json: initial }),
  );
  await page.goto("/collaboration?channel=thread-one");
  await page.getByRole("tab", { name: "Graph View" }).click();
  return page.getByRole("region", { name: "Playbook changes" });
}

test("a Card names the Playbook, its use and the number of departures", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  const card = {
    thread_id: "thread-two",
    number: 5,
    title: "Books",
    column: "doing",
    ending: null,
    conducted: true,
    shape: "chain",
    participant_count: 2,
    why: "Turn books into Skills",
    requester: "Alice",
    open_questions: 0,
    open_approvals: 0,
    tasks_by_status: { RUNNING: 1 },
    last_changed_at: "2026-12-11T00:00:00Z",
    closed_at: null,
    playbooks: {
      use: "adapted",
      items: [books],
      departures: [
        {
          key: "seat_replaced:write/writer",
          playbook: { id: "books", version: "1.0.0" },
          description: "The writer seat changed.",
          reason: "Not approved here.",
        },
        {
          key: "task_changed:write",
          playbook: { id: "books", version: "1.0.0" },
          description: "The deliverable changed.",
          reason: "Two books became one.",
        },
        {
          key: "seat_filled:write/checker",
          playbook: { id: "books", version: "1.0.0" },
          description: "checker filled by researcher.",
          seat: { kind: "agent", ref: "researcher" },
        },
      ],
    },
  };
  await page.route("**/api/nodes/default-node/kanban*", (route) =>
    route.fulfill({
      json: {
        planning: { cards: [], next_cursor: null },
        your_turn: { cards: [], next_cursor: null },
        doing: { cards: [card], next_cursor: null },
        stuck: { cards: [], next_cursor: null },
        ended: { cards: [], next_cursor: null },
      },
    }),
  );
  await page.goto("/kanban");
  await expect(
    page.getByText("Playbook: Books to Skills · adapted · 2 departures"),
  ).toBeVisible();
});

test("the Graph View lists each departure by Task, filled seats apart", async ({
  page,
}) => {
  const panel = await open(page);
  await expect(panel).toBeVisible();
  await expect(panel).toContainText("Books to Skills");
  await expect(panel).toContainText("adapted");
  await expect(panel).toContainText("The writer seat now recommends reviewer.");
  await expect(panel).toContainText(
    "Reason: The recommended Agent is not approved here.",
  );
  await expect(panel).toContainText("Seats the Conductor filled");
  await expect(panel).toContainText("checker filled by researcher.");
  await expect(panel).toContainText("left out, no reason given");
  await expect(panel).toContainText("Themes will not run.");
  await expect(panel).toContainText("not started");
  await expect(panel).toContainText("Verify waits for the check.");
});

test("saving from a Thread says the Conductor is writing the draft", async ({
  page,
}) => {
  await open(page, {
    ...snapshot,
    topology: { revision: 1, document: topologyDoc },
  });
  let requests = 0;
  await page.route("**/api/threads/thread-one/topology/drafts", (route) => {
    requests += 1;
    return route.fulfill({ status: 202, json: { pending: true } });
  });
  await page
    .getByText("Save as Playbook draft", { exact: true })
    .first()
    .click();
  const form = page.locator("form").filter({
    has: page.getByRole("button", { name: "Save as Playbook draft" }),
  });
  await form.getByLabel("Name", { exact: true }).fill("Books to Skills");
  await form.getByLabel("Description").fill("Turn books into Skills");
  await form.getByRole("button").click();
  const status = form.getByRole("status");
  await expect(status).toContainText(
    "The Conductor is writing the Playbook's text.",
  );
  await expect(status).toContainText("Registry");
  await expect(status).toContainText("not approved");
  expect(requests).toBe(1);
});

test("publishing a Playbook shows it in full and echoes the document digest", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  const entry = {
    id: "books",
    version: "1.0.0",
    kind: "playbook",
    name: { en: "Books to Skills" },
    description: { en: "Turn books into Skills" },
    capabilities: [],
    tags: [],
    languages: ["en"],
    skills: [],
    schema: {},
    config: playbookDoc(),
  };
  await page.route(/\/api\/marketplace\/packages\?/, (route) =>
    route.fulfill({ json: [] }),
  );
  await page.route("**/api/marketplace/installations", (route) =>
    route.fulfill({ json: [] }),
  );
  await page.route("**/api/marketplace/sources*", (route) =>
    route.fulfill({ json: [entry] }),
  );
  await page.route("**/api/marketplace/publication-access", (route) =>
    route.fulfill({
      json: {
        allowed: true,
        version: "1.0.0",
        document_digest: "sha256:books",
        dependencies: [{ id: "researcher", version: "1.0.0" }],
      },
    }),
  );
  let published: Record<string, unknown> | undefined;
  await page.route(/\/api\/marketplace\/packages$/, (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    published = route.request().postDataJSON();
    return route.fulfill({ json: {} });
  });
  await page.goto("/settings?view=marketplace");
  await page.getByLabel("Registered source").selectOption("books@1.0.0");
  await page.getByLabel("Package identifier").fill("books");
  await page.getByLabel("Display author").fill("Alice");
  const reading = page.getByRole("region", { name: "Playbook" });
  await expect(reading).toContainText("One Skill per book.");
  await expect(
    page.getByRole("list", { name: "Recommended Agents (dependencies)" }),
  ).toContainText("researcher@1.0.0");
  await page.getByRole("button", { name: "Publish registered source" }).click();
  await expect
    .poll(() => published)
    .toMatchObject({
      source: { id: "books", version: "1.0.0" },
      package_id: "books",
      document_digest: "sha256:books",
    });
});

const packageSummary = {
  key: "books-pkg",
  name: { en: "Books to Skills" },
  description: { en: "Turn books into Skills" },
  kind: "playbook",
  version: "1.0.0",
  author: "Alice",
  owner_tenant: "acme",
  permissions: [],
  capabilities: [],
  digest: "sha256:books",
  actions: ["read", "install"],
};

const topologyDoc = {
  participants: [
    { id: "writer", agent: "researcher", why: "Writes" },
    { id: "reviewer", agent: "researcher", why: "Checks" },
  ],
  threads: [
    {
      id: "handover",
      participants: ["writer", "reviewer"],
      writers: ["writer", "reviewer"],
      ask: [],
      pass: [["writer", "reviewer"]],
      why: "Hand the Skill to the check",
    },
  ],
  shape: { chain: ["writer", "reviewer"], why: "Check after writing" },
  entry_points: ["writer"],
  exit_points: ["reviewer"],
  why_entry_exit: "Work leaves after the check",
};

test("a recalled package shows why and disables Install", async ({ page }) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.route(/\/api\/marketplace\/packages\?/, (route) =>
    route.fulfill({ json: [packageSummary] }),
  );
  await page.route("**/api/marketplace/installations", (route) =>
    route.fulfill({ json: [] }),
  );
  await page.route("**/api/marketplace/sources*", (route) =>
    route.fulfill({ json: [] }),
  );
  await page.route(/\/api\/marketplace\/packages\/books-pkg$/, (route) =>
    route.fulfill({
      json: {
        summary: packageSummary,
        manifest: {
          permissions: [],
          entity: {
            id: "books",
            version: "1.0.0",
            kind: "playbook",
            config: playbookDoc(),
          },
        },
        audience: { revision: 1, tenants: ["acme"] },
        recall: {
          reason: "The owner withdrew this version.",
          recalled_at: "2026-12-11T09:00:00Z",
        },
      },
    }),
  );
  await page.goto("/settings?view=marketplace");
  await page.getByRole("button", { name: "Details" }).click();
  await expect(page.getByText("Recalled", { exact: true })).toBeVisible();
  await expect(
    page
      .getByText("The owner withdrew this version.", { exact: false })
      .first(),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Review and install" }),
  ).toBeDisabled();
  await expect(
    page.getByRole("button", { name: "Recall this version" }),
  ).toHaveCount(0);
});

test("a Deployment Administrator recalls a Playbook version with a reason", async ({
  page,
}) => {
  await setup(page, { administrator: true, locale: "en-US" });
  let recalled = false;
  await page.route(/\/api\/marketplace\/packages\?/, (route) =>
    route.fulfill({ json: [packageSummary] }),
  );
  await page.route(/\/api\/marketplace\/packages\/books-pkg$/, (route) =>
    route.fulfill({
      json: {
        summary: packageSummary,
        manifest: {
          permissions: [],
          entity: {
            id: "books",
            version: "1.0.0",
            kind: "playbook",
            config: playbookDoc(),
          },
        },
        audience: { revision: 1, tenants: ["acme"] },
        recall: recalled
          ? {
              reason: "The owner asked us to stop it.",
              recalled_at: "2026-12-11T10:00:00Z",
            }
          : null,
      },
    }),
  );
  let recallBody: Record<string, unknown> | undefined;
  await page.route(
    /\/api\/marketplace\/packages\/books-pkg\/recall$/,
    (route) => {
      recallBody = route.request().postDataJSON();
      recalled = true;
      return route.fulfill({
        json: {
          reason: "The owner asked us to stop it.",
          recalled_at: "2026-12-11T10:00:00Z",
        },
      });
    },
  );
  await page.goto("/settings?view=marketplace");
  await page.getByRole("button", { name: /Books to Skills/ }).click();
  await expect(
    page.getByRole("button", { name: "Recall this version" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Recall this version" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText(
    "This stops every new Thread and every new Duty Task",
  );
  await expect(dialog).toContainText("Running Threads continue untouched.");
  await expect(dialog).toContainText("It cannot be undone.");
  const reason = dialog.getByLabel("Reason for the Recall");
  await reason.fill("The owner asked us to stop it.");
  await expect(dialog.getByText("30 / 500")).toBeVisible();
  await dialog.getByRole("button", { name: "Recall this version" }).click();
  await expect
    .poll(() => recallBody)
    .toMatchObject({
      reason: "The owner asked us to stop it.",
    });
  await expect(page.getByText("Recalled", { exact: true })).toBeVisible();
  await expect(
    page.getByText("The owner asked us to stop it.", { exact: false }),
  ).toBeVisible();
});
