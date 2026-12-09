import { test, expect, type Page } from "@playwright/test";
import type { Snapshot } from "../src/topology/api";
import type { Topology } from "../src/topology/document";
import { setup } from "./collaboration-fixture";
const member = (id: string) => ({
  id,
  agent: id + "@1",
  why: "Expertise",
});
const doc = {
  participants: [member("writer"), member("reviewer")],
  threads: [
    {
      id: "handover",
      participants: ["writer", "reviewer"],
      writers: ["writer", "reviewer"],
      ask: [],
      pass: [["writer", "reviewer"]],
      why: "Independent review",
    },
  ],
  shape: { chain: ["writer", "reviewer"], why: "Serial review" },
  entry_points: ["writer"],
  exit_points: ["reviewer"],
  why_entry_exit: "Publish after review",
} satisfies Topology;
const snapshot = {
  conducted: true,
  conductor: {
    state: "awake",
    model: null,
    cost_nanocredits: 0,
    goal: { goal: "Publish findings" },
  },
  participants: [
    {
      id: "writer",
      state: "awake",
      current_work: { id: "t", title: "Draft report", status: "RUNNING" },
      cost_nanocredits: 12,
      open_questions: 1,
    },
  ],
  topology: { revision: 1, document: doc },
  can_write: true,
  thread_ids: { handover: "nested" },
} satisfies Snapshot;
async function open(page: Page, initial: Snapshot = snapshot) {
  await setup(page, {
    subject: true,
    locale: "en-US",
    threadCard: { card_number: 17, conducted: true },
  });
  await page.route("**/api/threads/thread-one/topology", (r) =>
    r.fulfill({ json: initial }),
  );
  await page.goto("/collaboration?channel=thread-one");
  await page.getByRole("tab", { name: "Graph View" }).click();
}
test("Thread URL opens its Card, regions, work, reasons and linked Thread", async ({
  page,
}) => {
  await open(page);
  await expect(page.getByText("T-17", { exact: true })).toBeVisible();
  await expect(
    page.getByText("Publish findings", { exact: false }),
  ).toBeVisible();
  await page
    .getByRole("list", { name: "Participant lanes" })
    .getByRole("button", { name: "writer" })
    .click();
  await expect(
    page.getByText("Reference · writer@1", { exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("link", { name: "Open Thread" })).toHaveAttribute(
    "href",
    "/collaboration?channel=nested",
  );
});
test("two Graph Views wait for Retry-After and recover in place", async ({
  page,
  browser,
  baseURL,
}) => {
  const other = await browser.newPage({ baseURL });
  try {
    await Promise.all(
      [page, other].map(async (view) => {
        await setup(view, {
          subject: true,
          locale: "en-US",
          threadCard: { card_number: 17, conducted: true },
        });
        let refusedAt: number | undefined;
        let recovered = false;
        await view.route("**/api/threads/thread-one/topology", (route) => {
          if (refusedAt === undefined) {
            refusedAt = Date.now();
            return route.fulfill({
              status: 429,
              headers: { "Retry-After": "3" },
              json: { error: "rate limited" },
            });
          }
          if (!recovered)
            expect(Date.now() - refusedAt).toBeGreaterThanOrEqual(2900);
          recovered = true;
          return route.fulfill({ json: snapshot });
        });
        await view.goto("/collaboration?channel=thread-one");
        await view.getByRole("tab", { name: "Graph View" }).click();
        await expect(
          view.getByRole("list", { name: "Participant lanes" }),
        ).toBeVisible();
        expect(recovered).toBe(true);
      }),
    );
  } finally {
    await other.close();
  }
});
test("replay steps from before the team and drops frames when access changes", async ({
  page,
}) => {
  await open(page);
  let denied = false;
  await page.route("**/api/threads/thread-one/topology/history", (r) =>
    denied
      ? r.fulfill({ status: 403, json: { error: "forbidden" } })
      : r.fulfill({
          json: {
            started_at: "2026-01-01T00:00:00Z",
            initial: { ...snapshot, topology: null },
            events: [
              {
                id: "e",
                kind: "topology_update",
                at: "2026-01-01T00:00:10Z",
                summary: "Team assembled",
                request: "Bring in a reviewer",
                reasons: ["Review before delivery"],
                snapshot,
              },
            ],
            next_cursor: null,
          },
        }),
  );
  await page.getByRole("button", { name: "Replay", exact: true }).click();
  await expect(page.getByRole("slider")).toBeVisible();
  await expect(
    page.getByRole("list", { name: "Participant lanes" }),
  ).toHaveCount(0);
  await page.getByRole("button", { name: "Next event" }).click();
  await expect(page.getByText("Bring in a reviewer")).toBeVisible();
  await expect(page.getByText("Review before delivery")).toBeVisible();
  denied = true;
  await expect(page.getByText("Bring in a reviewer")).toHaveCount(0);
});
test("editor reapplies onto a newer revision before sending one reasoned message", async ({
  page,
}) => {
  await open(page);
  await page.getByRole("button", { name: "Edit topology" }).click();
  const field = page.getByLabel("Topology document");
  await page.getByText("Participants and Threads", { exact: true }).click();
  await page.getByLabel("Edit item").selectOption("p/writer");
  const reference = page.getByLabel("Reference");
  await reference.fill("writer@2");
  await reference.press("Tab");
  expect(JSON.parse(await field.inputValue()).participants[0].agent).toBe(
    "writer@2",
  );
  const send = page.getByRole("button", { name: "Send Topology Request" });
  await expect(send).toBeDisabled();
  await page
    .getByLabel("Reason for the request")
    .fill("Coordinate the deadline");
  const latest = structuredClone(snapshot);
  latest.topology.revision = 2;
  latest.topology.document.participants[1].why = "New review requirement";
  await page.route("**/api/threads/thread-one/topology", (r) =>
    r.fulfill({ json: latest }),
  );
  const posts: Record<string, unknown>[] = [];
  await page.route("**/api/threads/thread-one/topology/requests", (r) => {
    expect(r.request().headers()["content-type"]).toBe("application/json");
    posts.push(r.request().postDataJSON());
    return r.fulfill({ json: {} });
  });
  await send.click();
  await expect(
    page.getByRole("alert").filter({ hasText: "latest revision" }),
  ).toBeVisible();
  expect(posts).toHaveLength(0);
  expect(JSON.parse(await field.inputValue()).participants[1].why).toBe(
    "New review requirement",
  );
  await send.click();
  await expect(field).toHaveCount(0);
  expect(posts).toHaveLength(1);
  expect(posts[0]).toMatchObject({
    expected_revision: 2,
    reason: "Coordinate the deadline",
  });
});
test("save the current revision as a Registry draft", async ({ page }) => {
  await open(page);
  let payload: unknown;
  await page.route("**/api/threads/thread-one/topology/drafts", (r) => {
    payload = r.request().postDataJSON();
    return r.fulfill({ json: { id: "independent-review", version: "1.0.0" } });
  });
  await page
    .getByText("Save topology as draft", { exact: true })
    .first()
    .click();
  const form = page.locator("form").filter({
    has: page.getByRole("button", { name: "Save topology as draft" }),
  });
  await form.getByLabel("Name", { exact: true }).fill("Independent review");
  await form.getByLabel("Description").fill("For reports");
  await form.getByRole("button").click();
  await expect(form.getByRole("status")).toContainText(
    "independent-review@1.0.0",
  );
  expect(payload).toEqual({
    revision: 1,
    name: "Independent review",
    description: "For reports",
  });
});
test("an empty conducted Thread allows a writer to design the first team", async ({
  page,
}) => {
  await open(page, { ...snapshot, topology: null, participants: [] });
  await expect(
    page.getByRole("list", { name: "Participant lanes" }),
  ).toHaveCount(0);
  await page.getByRole("button", { name: "Edit topology" }).click();
  await page.getByLabel("Topology document").fill(JSON.stringify(doc));
  await page
    .getByLabel("Reason for the request")
    .fill("Two reviewers requested");
  let request: unknown;
  await page.route("**/api/threads/thread-one/topology/requests", (r) => {
    request = r.request().postDataJSON();
    return r.fulfill({ json: {} });
  });
  await page.getByRole("button", { name: "Send Topology Request" }).click();
  await expect
    .poll(() => request)
    .toMatchObject({ expected_revision: 0, document: doc });
});
test("a missing Conductor model links to the editable Tenant default", async ({
  page,
}) => {
  await setup(page, {
    subject: true,
    locale: "en-US",
    tenantActions: ["tenant.update"],
  });
  await page.route("**/api/threads", (r) =>
    r.request().method() === "POST"
      ? r.fulfill({ status: 422, json: { code: "task_model_required" } })
      : r.fallback(),
  );
  let stored: unknown = null;
  await page.route("**/api/tenants/*/conductor-model", (r) => {
    if (r.request().method() === "PUT")
      stored = r.request().postDataJSON().task_model;
    return r.fulfill({ json: { task_model: stored } });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "New request", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog
    .getByRole("textbox", { name: "Request", exact: true })
    .fill("Review this report");
  await dialog
    .getByRole("button", { name: "Send request", exact: true })
    .click();
  await dialog
    .getByRole("link", { name: "Default Conductor model in Tenant settings" })
    .click();
  await page.getByLabel("Conductor model ID", { exact: true }).fill("analyst");
  await page.getByLabel("Conductor model version").fill("1.0.0");
  await page
    .locator("#conductor-model")
    .getByRole("button", { name: "Save", exact: true })
    .click();
  await expect
    .poll(() => stored)
    .toEqual({
      model: { id: "analyst", version: "1.0.0" },
      reasoning_effort: null,
    });
});
test("Registry authoring previews a saved topology and registers the document for approval", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/settings?view=registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("topology");
  await dialog.getByLabel("Topology document").fill(JSON.stringify(doc));
  await expect(
    dialog.getByRole("list", { name: "Participant lanes" }),
  ).toContainText("reviewer");
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Review reports");
  let body: unknown;
  await page.route("**/api/registry", (r) => {
    if (r.request().method() !== "POST") return r.fallback();
    body = r.request().postDataJSON();
    return r.fulfill({ json: { id: "review", version: "1.0.0" } });
  });
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  await expect
    .poll(() => body)
    .toMatchObject({ kind: "topology", config: doc });
});
test("the Duty history previews its pinned Registry topology", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  const duty = {
    id: "daily",
    title: "Daily report",
    thread_id: "thread-one",
    mission: "Check reports",
    procedure: "Review",
    agent: { id: "researcher", version: "1.0.0" },
    status: "active",
    requester: "alice",
    mine: true,
    trigger: null,
    saved_topology: { id: "review", version: "1.0.0" },
  };
  await page.route("**/api/duties?scope=mine", (r) =>
    r.fulfill({ json: [duty] }),
  );
  await page.route("**/api/duties/daily", (r) =>
    r.fulfill({ json: { duty, ticks: [] } }),
  );
  await page.route("**/api/registry/review/1.0.0", (r) =>
    r.fulfill({ json: { kind: "topology", config: doc } }),
  );
  await page.goto("/settings?view=schedules");
  await page.getByRole("button", { name: "Daily report", exact: true }).click();
  await expect(
    page.getByRole("list", { name: "Participant lanes" }),
  ).toContainText("reviewer");
});
test("large parallel teams stack equivalent shapes and keep every Participant lane", async ({
  page,
}) => {
  const members = Array.from({ length: 81 }, (_, i) => ({
    ...member("reviewer"),
    id: "slot" + i,
  }));
  const parallel = {
    ...doc,
    participants: members,
    threads: [],
    entry_points: members.map((p) => p.id),
    exit_points: members.map((p) => p.id),
    shape: {
      parallel: members.map((p) => ({ one: p.id, why: "Independent review" })),
      why: "Compare all batches",
    },
  };
  await open(page, {
    ...snapshot,
    topology: { revision: 2, document: parallel },
  });
  await expect(page.getByText("one ×81", { exact: true })).toBeVisible();
  await expect(
    page.getByRole("list", { name: "Participant lanes" }).getByRole("listitem"),
  ).toHaveCount(81);
});
test("Work Queue badges render live metrics and drill down into child item tasks", async ({
  page,
}) => {
  const queuedDoc: Topology = {
    participants: [
      { id: "hub", agent: "em@1.0.0", why: "Coordinate waves" },
      {
        id: "slide_author",
        external_agent: "claude-code-slides@1.0.0",
        why: "Author slides",
      },
      { id: "fact_checker", agent: "checker@1.0.0", why: "Verify figures" },
    ],
    threads: [
      {
        id: "hub-author",
        participants: ["hub", "slide_author"],
        writers: ["hub", "slide_author"],
        ask: [["hub", "slide_author"]],
        pass: [],
        why: "Dispatch",
      },
      {
        id: "author-check",
        participants: ["slide_author", "fact_checker"],
        writers: ["slide_author", "fact_checker"],
        ask: [],
        pass: [["slide_author", "fact_checker"]],
        why: "Review",
      },
    ],
    shape: {
      star: {
        hub: "hub",
        spokes: [
          {
            queue: "slide-sections",
            body: {
              chain: ["slide_author", "fact_checker"],
              why: "Author and check each section",
            },
          },
        ],
      },
      why: "Dispatch chapter waves",
    },
    entry_points: ["hub"],
    exit_points: ["hub"],
    why_entry_exit: "EM owns integration",
    load_balancing: [
      {
        queue: "slide-sections",
        scaling: { mode: "dynamic" },
        completion_criteria: "Each chapter section is drafted",
        why: "Dynamic scaling per chapter",
      },
    ],
  };
  await open(page, {
    ...snapshot,
    topology: { revision: 3, document: queuedDoc },
    // The ceiling is a person's control outside the document (ADR 0193).
    queue_limits: [
      {
        queue: "slide-sections",
        max_concurrency: 6,
        why_limit: "Protect ACP quota",
        revision: 2,
        updated_by: "alice",
        updated_at: "2026-12-07T00:00:00Z",
      },
    ],
    work_queues: [
      {
        queue: "slide-sections",
        current_wave: "wave-1",
        total: 3,
        pending: 0,
        running: 1,
        waiting_outage: 0,
        completed: 1,
        failed: 1,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: 2,
        max_concurrency: 6,
        circuit_broken: false,
        items: [
          {
            item_id: "ch-01",
            wave: "wave-1",
            status: "completed",
            output_dir: "/work/queues/slide-sections/ch-01/",
            child_task_id: "task-01",
            summary: "Completed chapter 1",
            acp: {
              exchange_id: "ex-123",
              harness: "claude-code",
              findings_ref: "/work/queues/slide-sections/ch-01/findings.md",
            },
          },
          {
            item_id: "ch-02",
            wave: "wave-1",
            status: "failed",
            output_dir: "/work/queues/slide-sections/ch-02/",
            error: "Missing source table",
          },
        ],
      },
    ],
  });
  await expect(
    page.getByText("External Agent", { exact: false }),
  ).toBeVisible();
  const badge = page.getByRole("button", {
    name: /Work Queue: slide-sections/,
  });
  await expect(badge).toContainText("1/3");
  await expect(badge).toContainText("Concurrency 2/6");
  await badge.click();
  const panel = page.getByRole("region", {
    name: "Work Queue · slide-sections",
  });
  await expect(panel).toContainText("ch-01");
  await expect(panel).toContainText("ex-123");
  await expect(panel).toContainText("Missing source table");
  await expect(panel).toContainText("Set by alice");
});

test("the Task plan reveals exact dependencies and submits a structural draft", async ({
  page,
}) => {
  await open(page, {
    ...snapshot,
    topology: null,
    task_plan: {
      plan: {
        revision: 3,
        entries: {
          sources: {
            execution: "running",
            task: {
              id: "sources",
              deliverable: "Source records",
              completion_criteria: "Signed records",
              dependencies: [],
            },
          },
          ledger: {
            execution: "finished",
            task: {
              id: "ledger",
              parent: "sources",
              deliverable: "Exact ledger",
              completion_criteria: "Readable exact version",
              dependencies: [],
            },
          },
          verify: {
            execution: "running",
            task: {
              id: "verify",
              deliverable: "Verify the ledger",
              completion_criteria: "Every entry checked",
              dependencies: [
                {
                  producer: "ledger",
                  result: "Signed ledger",
                  confirmed_by: "conductor",
                  version: "ledger-message",
                },
              ],
            },
          },
        },
      },
      proposals: [],
      observations: [],
      results: [],
    },
  });
  await expect(page.getByRole("heading", { name: "Exact ledger" })).toHaveCount(
    0,
  );
  await expect(
    page.getByRole("button", { name: "sources → verify Signed ledger" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "sources Expand" }).click();
  await expect(
    page.getByRole("heading", { name: "Exact ledger" }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "ledger → verify Signed ledger" })
    .click();
  await expect(page.getByText("ledger-message")).toBeVisible();

  await page.route(
    "**/api/threads/thread-one/topology/requests",
    async (route) => {
      expect(route.request().postDataJSON()).toMatchObject({
        expected_revision: 3,
        task_plan: true,
        document: {
          revision: 3,
          operations: [
            {
              operation: "append",
              task: {
                id: "summary",
                parent: "sources",
                deliverable: "Summary",
                completion_criteria: "Cites the ledger",
              },
            },
          ],
        },
      });
      await route.fulfill({
        json: {
          message_id: "sent",
          plan_review: { status: "draft", reviewing: "prior-review" },
        },
      });
    },
  );
  const plan = page.getByRole("region", { name: "Task plan" });
  await plan.getByText("Propose Task plan changes").click();
  await plan.getByLabel("Task ID").fill("summary");
  await plan.getByLabel("Parent Task").selectOption("sources");
  await plan.getByLabel("Deliverable").fill("Summary");
  await plan.getByLabel("Completion criteria").fill("Cites the ledger");
  await plan.getByRole("button", { name: "Draft Task" }).click();
  await plan.getByLabel("Reason").fill("The source material is ready.");
  await plan.getByRole("button", { name: "Send proposal" }).click();
  await expect(plan.getByRole("status")).toContainText("prior-review");
});
