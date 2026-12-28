import { test, expect, type Page } from "@playwright/test";
import type { PlaybookView } from "../src/generated/models";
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

const plan = (): PlaybookView => ({
  use: "adapted",
  items: [books],
  departures: [
    {
      key: "seat_replaced:write/writer",
      playbook: { id: "books", version: "1.0.0" },
      description: "The writer seat now recommends reviewer.",
      reason: "The recommended Agent is not approved here.",
    },
  ],
  seat_filled: [
    {
      key: "seat_filled:write/checker",
      playbook: { id: "books", version: "1.0.0" },
      description: "checker filled by researcher.",
      seat: { kind: "agent", ref: "researcher" },
    },
  ],
  tasks: [
    { playbook: books, task: "themes", status: "left_out" },
    { playbook: books, task: "verify", status: "not_started" },
  ],
});

const taskPlan = (): NonNullable<Snapshot["task_plan"]> => ({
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
  task_plan: taskPlan(),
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
      ],
      seat_filled: [
        {
          key: "seat_filled:write/checker",
          playbook: { id: "books", version: "1.0.0" },
          description: "checker filled by researcher.",
          seat: { kind: "agent", ref: "researcher" },
        },
      ],
      tasks: [],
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
  await page
    .getByText("Playbook: Books to Skills · adapted · 2 departures")
    .click();
  const details = page.getByRole("region", { name: "Playbook changes" });
  for (const text of [
    "1.0.0",
    "The writer seat changed.",
    "Not approved here.",
    "The deliverable changed.",
    "Two books became one.",
  ])
    await expect(details).toContainText(text);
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
  await expect(panel).toContainText("themes");
  await expect(panel).toContainText("not started");
  await expect(panel).toContainText("verify");
});

test("the Graph View marks Tasks that rest on a result known to be wrong", async ({
  page,
}) => {
  const plan = taskPlan();
  await open(page, {
    ...snapshot,
    task_plan: {
      ...plan,
      tainted_tasks: ["write"],
      confirmed_taints: [
        {
          taint_id: "2a0c1f5e-6c3b-4f0e-9d5e-1c8f6b7a9d01",
          deliverable_id: "2a0c1f5e-6c3b-4f0e-9d5e-1c8f6b7a9d02",
          reason: "The second chapter is missing.",
        },
        {
          taint_id: "2a0c1f5e-6c3b-4f0e-9d5e-1c8f6b7a9d03",
          deliverable_id: "2a0c1f5e-6c3b-4f0e-9d5e-1c8f6b7a9d04",
          source_hidden: true,
        },
      ],
    },
  });
  await expect(
    page.getByRole("article").filter({ hasText: "One Skill per book." }),
  ).toContainText("Uses a result that needs correction");
  await page.getByText("Results that need correction · 2").click();
  await expect(page.getByText("The second chapter is missing.")).toBeVisible();
  await expect(
    page.getByText("The reason is in a Thread you cannot read"),
  ).toBeVisible();
});

test("saving from the Task Plan submits its revision and shows the pending draft", async ({
  page,
}) => {
  await open(page);
  let request: unknown;
  await page.route("**/api/threads/thread-one/drafts", (route) => {
    request = route.request().postDataJSON();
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
  await expect(form.getByLabel("Description")).toHaveCount(0);
  await form.getByRole("button").click();
  const status = form.getByRole("status");
  await expect(status).toContainText(
    "The Conductor is writing the Playbook's text.",
  );
  await expect(status).toContainText("Registry");
  await expect(status).toContainText("not approved");
  expect(request).toEqual({
    revision: 3,
    name: "Books to Skills",
    description: "",
  });
});

test("an ended Task Plan shows the draft refusal and uses the plan revision when both projections exist", async ({
  page,
}) => {
  await open(page, {
    ...snapshot,
    can_write: false,
    topology: { revision: 1, document: topologyDoc },
  });
  let request: unknown;
  const refusal = "The Thread has ended and the draft could not be written.";
  await page.route("**/api/threads/thread-one/drafts", (route) => {
    request = route.request().postDataJSON();
    return route.fulfill({ status: 409, json: { error: refusal } });
  });
  const action = page
    .locator("summary")
    .filter({ hasText: "Save as Playbook draft" });
  await expect(action).toHaveCount(1);
  await action.click();
  const form = page.locator("form").filter({
    has: page.getByRole("button", { name: "Save as Playbook draft" }),
  });
  await form.getByLabel("Name", { exact: true }).fill("Books to Skills");
  await form.getByRole("button").click();
  await expect(form.getByRole("status")).toContainText(refusal);
  expect(request).toMatchObject({ revision: 3 });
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
  const original = playbookDoc();
  Object.assign(original.tasks[0], {
    required_byproducts: ["public/result.txt"],
  });
  original.tasks[0].topology.participants[0].ref = "source-writer@1";
  await page.route("**/api/marketplace/publication-access", (route) =>
    route.fulfill({
      json: {
        allowed: true,
        document: original,
        version: "1.0.0",
        document_digest: "sha256:books",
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
  await expect(reading).toContainText("public/result.txt");
  await expect(reading).toContainText("source-writer@1");
  await expect(
    page.getByRole("list", { name: "Recommended Agents" }),
  ).toContainText("researcher");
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
