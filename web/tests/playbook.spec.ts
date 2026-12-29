import { test, expect, type Page } from "@playwright/test";
import type { DeliveryView, Snapshot } from "../src/topology/api";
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
  entry_points: ["writer"],
  exit_points: ["reviewer"],
  why_entry_exit: "Publish after review",
} satisfies Topology;
/** A valid Playbook: two seats, one Task, and an independent check. */
const playbookDoc = (openSeat = false) => ({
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
          {
            id: "writer",
            kind: "agent",
            ref: "researcher",
            why: "Writes",
            instruction: "Keep page markers.",
          },
          openSeat
            ? {
                id: "checker",
                kind: "any",
                description: "Checks a Skill folder.",
                why: "Independent check",
              }
            : {
                id: "checker",
                kind: "agent",
                ref: "researcher",
                why: "Independent check",
              },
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
async function open(
  page: Page,
  initial: Snapshot = snapshot,
  locale: "en-US" | "ja-JP" = "en-US",
) {
  await setup(page, {
    subject: true,
    locale,
    threadCard: { card_number: 17, conducted: true },
  });
  await page.route("**/api/threads/thread-one/topology", (r) =>
    r.fulfill({ json: initial }),
  );
  await page.goto("/collaboration?channel=thread-one");
  await page.getByRole("tab", { name: "Graph View" }).click();
}
test("Thread URL opens its Card, graph, work, reasons and linked Thread", async ({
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
        await view.route("**/api/capabilities/approvals?*", (route) =>
          route.fulfill({ json: { items: [], next_cursor: null } }),
        );
        const refreshed = new Set<string>();
        view.on("response", (response) => {
          if (
            refusedAt === undefined ||
            !response.ok() ||
            Date.now() - refusedAt < 2900
          )
            return;
          const { pathname, searchParams } = new URL(response.url());
          if (pathname === "/api/threads/thread-one") refreshed.add("thread");
          if (
            pathname === "/api/capabilities/approvals" &&
            searchParams.get("state") === "pending"
          )
            refreshed.add("approvals");
        });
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
        await expect
          .poll(() => [...refreshed].sort(), { timeout: 10_000 })
          .toEqual(["approvals", "thread"]);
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
              {
                id: "loop",
                kind: "topology_update",
                at: "2026-01-01T00:00:20Z",
                summary: "Review can return for three rounds",
                snapshot: {
                  ...snapshot,
                  topology: {
                    revision: 2,
                    document: {
                      ...doc,
                      threads: [
                        {
                          ...doc.threads[0],
                          pass: [
                            ["writer", "reviewer"],
                            ["reviewer", "writer"],
                          ],
                          back: [
                            {
                              pair: ["reviewer", "writer"],
                              rounds: 3,
                              control: "break_continue",
                            },
                          ],
                        },
                      ],
                    },
                  },
                },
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
  await page.getByRole("button", { name: "Next event" }).click();
  await expect(
    page.getByText(
      "Pass reviewer → writer (Back Pass · ×3 · Break / continue)",
      { exact: false },
    ),
  ).toBeVisible();
  await expect(page.locator('[data-topology-thread="handover"]')).toHaveClass(
    "text-primary",
  );
  await page.getByRole("button", { name: "Previous event" }).click();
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
test("drawing Threads and editing a Back Pass sends the written graph", async ({
  page,
}) => {
  const draft: Topology = {
    ...doc,
    participants: [
      ...doc.participants,
      member("publisher"),
      member("observer"),
    ],
    threads: [],
    exit_points: ["publisher"],
  };
  await open(page, { ...snapshot, topology: { revision: 1, document: draft } });
  await page.getByRole("button", { name: "Edit topology" }).click();
  const editor = page.locator("details").filter({
    has: page.getByText("Participants and Threads", { exact: true }),
  });
  await editor.getByText("Participants and Threads", { exact: true }).click();
  const graph = editor.getByLabel("Topology drawing");
  const node = (id: string) =>
    graph.locator(
      `[data-topology-target="participant"][data-topology-id="${id}"]`,
    );
  await node("writer").dragTo(node("reviewer"));
  await expect(editor.getByLabel("Edit item")).toHaveValue("t/thread-1");
  const edge = graph.locator('[data-topology-thread="thread-1"]');
  await expect(edge.locator("circle")).toHaveCount(0);
  await node("publisher").dragTo(
    graph.getByRole("button", { name: "thread-1" }),
  );
  const point = edge.locator("circle");
  await expect(point).toBeVisible();
  const bounds = await point.boundingBox();
  if (!bounds) throw new Error("Thread point has no position");
  const observer = await node("observer").boundingBox();
  if (!observer) throw new Error("Observer node has no position");
  await page.mouse.move(
    observer.x + observer.width / 2,
    observer.y + observer.height / 2,
  );
  await page.mouse.down();
  await page.mouse.move(
    bounds.x + bounds.width / 2,
    bounds.y + bounds.height / 2,
    { steps: 5 },
  );
  await page.mouse.up();
  await expect(
    editor
      .getByRole("group", { name: "Participants", exact: true })
      .getByLabel("observer"),
  ).toBeChecked();

  const ask = editor.getByRole("group", { name: "Ask", exact: true });
  await ask.getByLabel("Ask · From").selectOption("writer");
  await ask.getByLabel("Ask · To").selectOption("observer");
  await ask.getByRole("button", { name: "Add", exact: true }).click();
  await expect(
    edge.locator("title").filter({ hasText: "Ask writer → observer" }),
  ).toHaveCount(2);

  const pass = editor.getByRole("group", { name: "Pass", exact: true });
  for (const [from, to] of [
    ["writer", "reviewer"],
    ["reviewer", "writer"],
    ["reviewer", "publisher"],
  ]) {
    await pass.getByLabel("Pass · From").selectOption(from);
    await pass.getByLabel("Pass · To").selectOption(to);
    await pass.getByRole("button", { name: "Add", exact: true }).click();
  }
  const closing = pass.getByRole("group", { name: "reviewer → writer" });
  await closing.getByLabel("Back Pass").check();
  const rounds = closing.getByLabel("Rounds (blank for unbounded)");
  const control = closing.getByLabel("Loop control");
  await expect(control).toHaveValue("fixed");
  await rounds.fill("3");
  await rounds.press("Tab");
  await control.selectOption("break_continue");
  await expect(edge).toContainText("↶3 ⎋");
  await control.selectOption("fixed");
  await rounds.fill("");
  await rounds.press("Tab");
  await expect(control).toHaveValue("break_continue");
  await expect(control).toBeDisabled();
  await expect(edge).toContainText("↶∞ ⎋");
  await editor
    .getByLabel("Reason", { exact: true })
    .fill("Revise the draft before publishing");

  let request: { document: Topology } | undefined;
  await page.route(
    "**/api/threads/thread-one/topology/requests",
    async (route) => {
      request = route.request().postDataJSON();
      await route.fulfill({ json: {} });
    },
  );
  await page.getByLabel("Reason for the request").fill("Add an editorial loop");
  await page.getByRole("button", { name: "Send Topology Request" }).click();
  await expect
    .poll(() => request?.document)
    .toEqual({
      ...draft,
      threads: [
        {
          id: "thread-1",
          participants: ["writer", "reviewer", "publisher", "observer"],
          writers: ["writer", "reviewer"],
          ask: [["writer", "observer"]],
          pass: [
            ["writer", "reviewer"],
            ["reviewer", "writer"],
            ["reviewer", "publisher"],
          ],
          wake: "named",
          back: [{ pair: ["reviewer", "writer"], control: "break_continue" }],
          why: "Revise the draft before publishing",
        },
      ],
    });
});
test("save the current revision as a Registry draft", async ({ page }) => {
  await open(page);
  let payload: unknown;
  await page.route("**/api/threads/thread-one/drafts", (r) => {
    payload = r.request().postDataJSON();
    return r.fulfill({ json: { id: "independent-review", version: "1.0.0" } });
  });
  await page
    .getByText("Save as Playbook draft", { exact: true })
    .first()
    .click();
  const form = page.locator("form").filter({
    has: page.getByRole("button", { name: "Save as Playbook draft" }),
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
test("Registry authoring reads a Playbook and registers the document for approval", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/settings?view=registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("playbook");
  const playbook = playbookDoc();
  const invalid = structuredClone(playbook);
  Object.assign(invalid.tasks[0], { required_byproducts: ["../private"] });
  await dialog.getByLabel("Playbook document").fill(JSON.stringify(invalid));
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Turn books into Skills");
  await page.route(
    "**/api/registry",
    (route) =>
      route.fulfill({
        status: 400,
        json: {
          error: "Invalid document",
          violations: [
            {
              code: "invalid_required_byproduct",
              path: "/tasks/write/required_byproducts",
              message: "Use a relative Node Drive path.",
            },
          ],
        },
      }),
    { times: 1 },
  );
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  await expect(
    dialog.getByRole("group", { name: /Task · write/ }),
  ).toContainText("Use a relative Node Drive path.");
  await dialog.getByLabel("Playbook document").fill(JSON.stringify(playbook));
  await expect(
    dialog.getByRole("group", { name: /Task · write/ }),
  ).toBeVisible();
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Turn books into Skills");
  let body: unknown;
  await page.route("**/api/registry", (r) => {
    if (r.request().method() !== "POST") return r.fallback();
    body = r.request().postDataJSON();
    return r.fulfill({ json: { id: "books", version: "1.0.0" } });
  });
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  await expect
    .poll(() => body)
    .toMatchObject({ kind: "playbook", config: playbook });
});
test("the Duty history reads its pinned Playbook in full", async ({ page }) => {
  await setup(page, { subject: true, locale: "en-US" });
  const duty = {
    id: "daily",
    title: "Daily report",
    thread_id: "thread-one",
    mission: "Check reports",
    procedure: "Review",
    // The server names one target, so a Playbook Duty has no Agent.
    agent: null,
    status: "active",
    requester: "alice",
    mine: true,
    trigger: null,
    playbook: { id: "books", version: "1.0.0" },
  };
  await page.route("**/api/duties?scope=mine", (r) =>
    r.fulfill({ json: [duty] }),
  );
  await page.route("**/api/duties/daily", (r) =>
    r.fulfill({ json: { duty, ticks: [] } }),
  );
  await page.route("**/api/registry/books/1.0.0", (r) =>
    r.fulfill({
      json: {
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
      },
    }),
  );
  await page.goto("/settings?view=schedules");
  await page.getByRole("button", { name: "Daily report", exact: true }).click();
  const reading = page.getByRole("region", { name: "Playbook" });
  await expect(reading).toContainText("One Skill per book.");
  await expect(reading).toContainText("Every book has a Skill.");
  await expect(reading).toContainText("Writes");
});
test("large teams render one node and lane for every Participant", async ({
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
  };
  await open(page, {
    ...snapshot,
    topology: { revision: 2, document: parallel },
  });
  await expect(
    page.getByLabel("Topology drawing").getByRole("button"),
  ).toHaveCount(81);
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
        ask: [],
        pass: [["hub", "slide_author"]],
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
      {
        id: "check-hub",
        participants: ["fact_checker", "hub"],
        writers: ["fact_checker", "hub"],
        ask: [],
        pass: [["fact_checker", "hub"]],
        back: [{ pair: ["fact_checker", "hub"], rounds: 1 }],
        why: "Return reviewed work",
      },
    ],
    entry_points: ["hub"],
    exit_points: ["hub"],
    why_entry_exit: "EM owns integration",
    load_balancing: [
      {
        queue: "slide-sections",
        members: ["slide_author", "fact_checker"],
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
  await page.getByRole("button", { name: "Edit topology" }).click();
  await page.getByText("Participants and Threads", { exact: true }).click();
  await page.getByLabel("Edit item").selectOption("q/slide-sections");
  const members = page.getByRole("group", {
    name: "Participants",
    exact: true,
  });
  await expect(members.getByLabel("slide_author")).toBeChecked();
  await expect(members.getByLabel("fact_checker")).toBeChecked();
  await members.getByLabel("fact_checker").uncheck();
  const edited: Topology = JSON.parse(
    await page.getByLabel("Topology document").inputValue(),
  );
  expect(edited.load_balancing?.[0].members).toEqual(["slide_author"]);
});

test("a person resumes or closes a Breaker Hold beside the queue limit", async ({
  page,
}) => {
  const heldDoc: Topology = {
    participants: [
      { id: "hub", agent: "em@1.0.0", why: "Coordinate waves" },
      { id: "reader", agent: "reader@1.0.0", why: "Read page ranges" },
    ],
    threads: [
      {
        id: "hub-reader",
        participants: ["hub", "reader"],
        writers: ["hub", "reader"],
        ask: [],
        pass: [
          ["hub", "reader"],
          ["reader", "hub"],
        ],
        why: "Dispatch and return",
      },
    ],
    entry_points: ["hub"],
    exit_points: ["hub"],
    why_entry_exit: "EM owns integration",
    load_balancing: [
      {
        queue: "pages",
        members: ["reader"],
        scaling: { mode: "dynamic" },
        completion_criteria: "Each page range is read",
        why: "One reader per range",
      },
    ],
  };
  const held = {
    queue: "pages",
    current_wave: "wave-1",
    total: 4,
    pending: 2,
    running: 0,
    waiting_outage: 0,
    completed: 0,
    failed: 2,
    fold_conflicts: 0,
    cancelled: 0,
    current_concurrency: 0,
    circuit_broken: true,
    breaker_hold: {
      reason: "Circuit breaker tripped after 2 consecutive initial failures.",
      failed_items: ["p-01", "p-02"],
      conductor_resumes_left: 0,
      person_required: true,
    },
    items: [],
  };
  await open(page, {
    ...snapshot,
    topology: { revision: 3, document: heldDoc },
    queue_limits: [],
    work_queues: [held],
  });
  // Registered after open() so it wins over the fixture's catch-all.
  const requests: string[] = [];
  await page.route("**/api/threads/thread-one/queues/pages/*", (route) => {
    const request = route.request();
    requests.push(request.method() + " " + new URL(request.url()).pathname);
    if (request.url().endsWith("/limit"))
      return route.fulfill({
        json: {
          revision: 1,
          limit: {
            queue: "pages",
            max_concurrency: 2,
            why_limit: "One reader per range",
            revision: 1,
            updated_by: "alice",
            updated_at: "2026-12-17T00:00:00Z",
          },
        },
      });
    return route.fulfill({
      json: { ...held, circuit_broken: false, breaker_hold: null },
    });
  });
  await page.getByRole("button", { name: /Work Queue: pages/ }).click();
  const panel = page.getByRole("region", { name: "Work Queue · pages" });
  await expect(panel.getByRole("alert")).toContainText(
    "Held items: p-01, p-02",
  );
  await expect(panel.getByRole("alert")).toContainText(
    "The Conductor has used its resumes.",
  );
  const editQueue = async () => {
    await page.getByRole("button", { name: "Edit topology" }).click();
    await page.getByText("Participants and Threads", { exact: true }).click();
    await page.getByLabel("Edit item").selectOption("q/pages");
  };
  await editQueue();
  const hold = page.getByRole("group", { name: "Breaker Hold" });
  await expect(hold).toContainText("Circuit breaker tripped after");
  // The limit beside it reaches the same queue route.
  await page.getByLabel("Max concurrency").fill("2");
  await page.getByLabel("Max concurrency").blur();
  await expect(page.getByText("The queue limit is saved.")).toBeVisible();
  // Closing asks first; dismissing it sends nothing.
  page.once("dialog", (dialog) => dialog.dismiss());
  await hold.getByRole("button", { name: "Close queue" }).click();
  await hold.getByRole("button", { name: "Resume queue" }).click();
  await expect(
    page.getByText("The queue resumed. Held items run first."),
  ).toBeVisible();
  await expect(hold).toBeHidden();
  // The hold is back after a reload; closing it this time.
  await page.reload();
  await page.getByRole("tab", { name: "Graph View" }).click();
  await editQueue();
  page.once("dialog", (dialog) => dialog.accept());
  await hold.getByRole("button", { name: "Close queue" }).click();
  await expect(page.getByText("The queue is closed.")).toBeVisible();
  await expect(hold).toBeHidden();
  expect(requests).toEqual([
    "PUT /api/threads/thread-one/queues/pages/limit",
    "POST /api/threads/thread-one/queues/pages/resume",
    "POST /api/threads/thread-one/queues/pages/close",
  ]);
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
      const task = route.request().postDataJSON().document.operations[0].task;
      if (task.topology?.shape) {
        await route.fulfill({
          json: {
            message_id: "rejected",
            plan_review: {
              status: "refused",
              violations: [
                {
                  code: "shape_removed",
                  path: "/operations/0/task/topology/shape",
                  message: "Rewrite using threads and back.",
                },
              ],
            },
          },
        });
        return;
      }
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
  const editor = plan.getByRole("textbox", { name: "Plan changes (JSON)" });
  const draft = await editor.inputValue();
  const legacy = JSON.parse(draft);
  legacy[0].task.topology = { shape: "one" };
  await editor.fill(JSON.stringify(legacy));
  await plan.getByRole("button", { name: "Send proposal" }).click();
  await expect(plan.getByRole("status")).toContainText("shape_removed");
  await expect(plan.getByRole("status")).toContainText(
    "/operations/0/task/topology/shape",
  );
  await expect(plan.getByRole("status")).toContainText(
    "Rewrite using threads and back.",
  );
  await expect(editor).toHaveValue(JSON.stringify(legacy));
  await expect(plan.getByLabel("Reason")).toHaveValue(
    "The source material is ready.",
  );
  await editor.fill(draft);
  await plan.getByRole("button", { name: "Send proposal" }).click();
  await expect(plan.getByRole("status")).toContainText("prior-review");
});

test("Thread start offers Playbooks and refuses as-written use with the reason", async ({
  page,
}) => {
  await setup(page, {
    subject: true,
    locale: "en-US",
    playbooks: [
      { id: "books", name: "Books to Skills", config: playbookDoc() },
      { id: "open", name: "Open Seats", config: playbookDoc(true) },
    ],
  });
  await page.goto("/");
  await page.getByRole("button", { name: "New request", exact: true }).click();
  const dialog = page.getByRole("dialog");
  const asWritten = dialog.getByRole("radio", { name: "Use it as written" });
  await dialog.getByRole("checkbox", { name: /Books to Skills/ }).check();
  await expect(asWritten).toBeEnabled();
  await dialog.getByRole("checkbox", { name: /Open Seats/ }).check();
  await expect(asWritten).toBeDisabled();
  await expect(
    dialog.getByText("Only one Playbook can be used as written."),
  ).toBeVisible();
  await dialog.getByRole("checkbox", { name: /Open Seats/ }).uncheck();
  await dialog.getByRole("checkbox", { name: /Books to Skills/ }).uncheck();
  await dialog.getByRole("checkbox", { name: /Open Seats/ }).check();
  await expect(asWritten).toBeDisabled();
  await expect(
    dialog.getByText(/cannot run as written: write\/checker/),
  ).toBeVisible();
  await expect(dialog.getByText(/Open Seats/).first()).toBeVisible();
});

test("Thread start sends the chosen Playbook and as-written use", async ({
  page,
}) => {
  await setup(page, {
    subject: true,
    locale: "en-US",
    playbooks: [
      { id: "books", name: "Books to Skills", config: playbookDoc() },
    ],
  });
  let body: Record<string, unknown> | undefined;
  await page.route("**/api/threads", (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    body = route.request().postDataJSON();
    return route.fulfill({ json: { id: "thread-new" } });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "New request", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog
    .getByRole("textbox", { name: "Request", exact: true })
    .fill("Turn these books into Skills");
  await dialog.getByRole("checkbox", { name: /Books to Skills/ }).check();
  await dialog.getByRole("radio", { name: "Use it as written" }).check();
  await dialog
    .getByRole("button", { name: "Send request", exact: true })
    .click();
  await expect
    .poll(() => body)
    .toMatchObject({
      request: "Turn these books into Skills",
      playbooks: [{ id: "books", version: "1.0.0" }],
      playbook_use: "as_written",
    });
});

test("Thread start asks for the standing Duty a Playbook leaves open", async ({
  page,
}) => {
  const config = playbookDoc();
  Object.assign(config.tasks[0].topology, {
    duties: [
      {
        kind: "standing",
        id: "mail",
        why: "The supplier answers by mail.",
        description: "Reads the supplier's mail.",
      },
    ],
  });
  await setup(page, {
    subject: true,
    locale: "en-US",
    playbooks: [{ id: "books", name: "Books to Skills", config }],
  });
  await page.route("**/api/duties?scope=mine", (route) =>
    route.fulfill({
      json: [
        { id: "duty-mail", title: "Supplier mail", status: "active" },
        { id: "duty-old", title: "Old mail", status: "ended" },
      ],
    }),
  );
  let body: Record<string, unknown> | undefined;
  await page.route("**/api/threads", (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    body = route.request().postDataJSON();
    return route.fulfill({ json: { id: "thread-new" } });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "New request", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog
    .getByRole("textbox", { name: "Request", exact: true })
    .fill("Turn these books into Skills");
  await dialog.getByRole("checkbox", { name: /Books to Skills/ }).check();
  const asWritten = dialog.getByRole("radio", { name: "Use it as written" });
  await expect(asWritten).toBeDisabled();
  await expect(
    dialog.getByText("Reads the supplier's mail.").first(),
  ).toBeVisible();
  const key = config.tasks[0].id + "/mail";
  const choice = dialog.getByLabel("Your Duty for · " + key);
  await expect(choice.getByRole("option", { name: "Old mail" })).toHaveCount(0);
  await choice.selectOption({ label: "Supplier mail" });
  await asWritten.check();
  await dialog
    .getByRole("button", { name: "Send request", exact: true })
    .click();
  await expect
    .poll(() => body)
    .toMatchObject({
      playbook_use: "as_written",
      standing_duties: { books: { [key]: "duty-mail" } },
    });
});

test("Duty form offers only Playbooks without Open Seats and sends one", async ({
  page,
}) => {
  await setup(page, {
    subject: true,
    locale: "en-US",
    playbooks: [
      { id: "books", name: "Books to Skills", config: playbookDoc() },
      { id: "open", name: "Open Seats", config: playbookDoc(true) },
    ],
  });
  let body: Record<string, unknown> | undefined;
  await page.route("**/api/threads/thread-one/duties", (route) => {
    if (route.request().method() !== "POST") return route.fulfill({ json: [] });
    body = route.request().postDataJSON();
    return route.fulfill({ json: { id: "daily" } });
  });
  await page.goto("/collaboration?channel=thread-one");
  await page.getByRole("tab", { name: "Duties" }).click();
  await page
    .getByRole("button", { name: "Register a Duty", exact: true })
    .click();
  const form = page
    .locator("form")
    .filter({ has: page.getByLabel("Mission (asked of every Task)") });
  await form.getByLabel("Name", { exact: true }).fill("Daily");
  await form
    .getByLabel("Mission (asked of every Task)")
    .fill("Check the reports");
  await form.getByLabel("Who carries out the work").selectOption("playbook");
  await expect(form.getByLabel("Agent ID")).toHaveCount(0);
  const playbook = form.getByLabel("Playbook", { exact: true });
  await expect(playbook.locator("option")).toHaveCount(2);
  await expect(playbook).not.toContainText("Open Seats");
  await playbook.selectOption("books@1.0.0");
  await form.getByRole("button", { name: "Save", exact: true }).click();
  await expect
    .poll(() => body)
    .toMatchObject({
      title: "Daily",
      playbook: { id: "books", version: "1.0.0" },
    });
  expect(body).not.toHaveProperty("agent");
});

test("Duty form hands the work to the Conductor once it has a Goal", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  let body: Record<string, unknown> | undefined;
  await page.route("**/api/threads/thread-one/duties", (route) => {
    if (route.request().method() !== "POST") return route.fulfill({ json: [] });
    body = route.request().postDataJSON();
    return route.fulfill({ json: { id: "stock" } });
  });
  await page.goto("/collaboration?channel=thread-one");
  await page.getByRole("tab", { name: "Duties" }).click();
  await page
    .getByRole("button", { name: "Register a Duty", exact: true })
    .click();
  const form = page
    .locator("form")
    .filter({ has: page.getByLabel("Mission (asked of every Task)") });
  await form.getByLabel("Name", { exact: true }).fill("Stock");
  await form
    .getByLabel("Mission (asked of every Task)")
    .fill("Keep the shelves stocked");
  await form.getByLabel("Who carries out the work").selectOption("conductor");
  const save = form.getByRole("button", { name: "Save", exact: true });
  await save.click();
  await expect(
    form.getByRole("alert").filter({ hasText: "The Conductor needs a Goal" }),
  ).toBeVisible();
  await form.getByLabel("Goal", { exact: true }).fill("Every shelf is full.");
  await save.click();
  await expect
    .poll(() => body)
    .toMatchObject({ conductor: true, goal: "Every shelf is full." });
  expect(body).not.toHaveProperty("agent");
  expect(body).not.toHaveProperty("playbook");
});

test("Playbook editor shows each violation on its Task and refuses to save", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/settings?view=registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("playbook");
  await dialog
    .getByLabel("Playbook document")
    .fill(JSON.stringify(playbookDoc()));
  const task = dialog.getByRole("group", { name: /Task · write/ });
  await expect(task.getByLabel("Deliverable")).toHaveValue(
    "One Skill per book.",
  );
  await task.getByLabel("Deliverable").fill("");
  await task.getByLabel("Deliverable").blur();
  await expect(
    task.getByRole("list", { name: "Task violations" }),
  ).toContainText("Name the deliverable.");
  await dialog.getByLabel("Name", { exact: true }).fill("Books to Skills");
  await dialog
    .getByLabel("Description", { exact: true })
    .fill("Turn books into Skills");
  let posted = false;
  await page.route("**/api/registry", (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    posted = true;
    return route.fulfill({ json: { id: "books", version: "1.0.0" } });
  });
  await dialog
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  await expect(
    dialog.getByText("Fix the Playbook violations before saving."),
  ).toBeVisible();
  expect(posted).toBe(false);
});

test("Playbook editor adds a Task and an Open Seat", async ({ page }) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/settings?view=registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("playbook");
  const field = dialog.getByLabel("Playbook document");
  await field.fill(JSON.stringify(playbookDoc()));
  const tasks = dialog.getByRole("group", { name: /^Tasks/ });
  await tasks.getByLabel("New Task ID").fill("review");
  await tasks.getByRole("button", { name: "Add Task" }).click();
  await expect(dialog.getByLabel("Task", { exact: true })).toHaveValue("1");
  await dialog.getByText("Participants and Threads", { exact: true }).click();
  await dialog.getByLabel("New item ID").fill("helper");
  await dialog.getByRole("button", { name: "Add seat" }).click();
  await dialog.getByLabel("Edit item").selectOption("p/helper");
  await dialog.getByLabel("Seat description").fill("Helps the writer");
  await dialog.getByLabel("Seat reason").fill("One helper per Task");
  const document = JSON.parse(await field.inputValue());
  expect(document.tasks).toHaveLength(2);
  expect(document.tasks[1].id).toBe("review");
  expect(
    document.tasks[1].topology.participants.some(
      (seat: { id: string; kind: string }) =>
        seat.id === "helper" && seat.kind === "any",
    ),
  ).toBe(true);
});

test("a Playbook version is read in full and exported as one file", async ({
  page,
}) => {
  await setup(page, {
    subject: true,
    locale: "en-US",
    playbooks: [
      { id: "books", name: "Books to Skills", config: playbookDoc() },
    ],
  });
  await page.goto("/settings?view=registry");
  await page.locator('[data-registry-kind="all"]').click();
  await page
    .locator(".entity-card")
    .filter({ hasText: "Books to Skills" })
    .click();
  const reading = page.getByRole("region", { name: "Playbook" });
  await expect(reading).toContainText(
    "Turn the books in the Thread into Skills.",
  );
  await expect(reading).toContainText("Every book has a Skill.");
  await expect(reading).toContainText("One Skill per book.");
  await expect(reading).toContainText("Keep page markers.");
  const [download] = await Promise.all([
    page.waitForEvent("download"),
    page.getByRole("button", { name: "Export Playbook" }).click(),
  ]);
  expect(download.suggestedFilename()).toBe("books-1.0.0.json");
});

test("Playbook import sends the file and lists the missing Agents", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/settings?view=registry");
  await page
    .getByRole("button", { name: "Register entity", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Entity type").selectOption("playbook");
  const ghost = playbookDoc();
  ghost.tasks[0].topology.participants[0].ref = "ghost-writer@2.0.0";
  ghost.tasks[0].topology.participants[1].ref = "ghost-checker@2.0.0";
  const file = (config: unknown) => ({
    id: "books",
    version: "1.0.0",
    name: { en: "Books to Skills" },
    description: { en: "Turn books into Skills" },
    config,
  });
  let missing = true;
  let posted: unknown;
  await page.route("**/api/registry/playbooks/import", (route) => {
    posted = route.request().postDataJSON();
    if (!missing)
      return route.fulfill({ json: { id: "books", version: "1.0.0" } });
    missing = false;
    return route.fulfill({
      status: 400,
      json: {
        error: "The Playbook recommends Agents this Node does not have.",
        violations: [
          {
            rule: "marketplace",
            code: "agent_missing",
            path: "/tasks/write/topology/participants/writer/ref",
            message: "ghost-writer is not approved on this Node.",
          },
          {
            rule: "marketplace",
            code: "agent_missing",
            path: "/tasks/write/topology/participants/checker/ref",
            message: "ghost-checker is not approved on this Node.",
          },
        ],
      },
    });
  });
  await dialog.getByLabel("Import Playbook").setInputFiles({
    name: "ghost.json",
    mimeType: "application/json",
    buffer: Buffer.from(JSON.stringify(file(ghost))),
  });
  await expect(dialog.getByText("The import is refused.")).toBeVisible();
  const agents = dialog.getByRole("list", {
    name: "Missing recommended Agents",
  });
  await expect(agents).toContainText("ghost-writer@2.0.0");
  await expect(agents).toContainText("write/writer");
  await expect(agents).toContainText("ghost-checker@2.0.0");
  await expect(agents).toContainText("write/checker");
  await dialog.getByLabel("Import Playbook").setInputFiles({
    name: "books.json",
    mimeType: "application/json",
    buffer: Buffer.from(JSON.stringify(file(ghost))),
  });
  await expect(
    dialog.getByText(/Playbook imported into the Registry/),
  ).toBeVisible();
  await expect(dialog.getByText(/not approved/)).toBeVisible();
  expect(posted).toMatchObject({ id: "books", config: ghost });
});

for (const [id, source] of [
  ["ad", "b"],
  ["bc", "a"],
]) {
  test(`dragging to crossing Thread ${id} extends only that Thread`, async ({
    page,
  }) => {
    const draft: Topology = {
      ...doc,
      participants: ["a", "b", "c", "d"].map(member),
      entry_points: ["a", "b"],
      exit_points: ["c", "d"],
      threads: ["ad", "bc"].map((name) => ({
        ...doc.threads[0],
        id: name,
        participants: [...name],
        writers: [...name],
        pass: [[name[0], name[1]]],
      })),
    };
    await open(page, {
      ...snapshot,
      topology: { revision: 1, document: draft },
    });
    await page.getByRole("button", { name: "Edit topology" }).click();
    const editor = page.locator("details").filter({
      has: page.getByText("Participants and Threads", { exact: true }),
    });
    await editor.getByText("Participants and Threads", { exact: true }).click();
    const graph = editor.getByLabel("Topology drawing");
    await graph
      .locator(
        `[data-topology-target="participant"][data-topology-id="${source}"]`,
      )
      .dragTo(graph.getByRole("button", { name: id, exact: true }), {
        timeout: 5000,
      });
    await expect(editor.getByLabel("Edit item")).toHaveValue("t/" + id);
    await expect(
      graph.locator(`[data-topology-thread="${id}"] circle`),
    ).toHaveCount(1);
    await expect(graph.locator("[data-topology-thread] circle")).toHaveCount(1);
  });
}

function ocrRevisionDoc(includeAuditor: boolean): Topology {
  const participants = [
    member("feeder"),
    member("reader"),
    member("reviewer"),
    ...(includeAuditor ? [member("auditor")] : []),
    member("joiner"),
    member("collector"),
  ];
  const threads: Topology["threads"] = [
    {
      id: "feed-read",
      participants: ["feeder", "reader"],
      writers: ["feeder", "reader"],
      ask: [],
      pass: [["feeder", "reader"]],
      why: "Submit pages to queue",
    },
    {
      id: "read-review",
      participants: ["reader", "reviewer"],
      writers: ["reader", "reviewer"],
      ask: [["reader", "reviewer"]],
      pass: [["reader", "reviewer"]],
      why: "Check OCR extraction",
    },
    {
      id: "review-join",
      participants: ["reviewer", "joiner"],
      writers: ["reviewer", "joiner"],
      ask: [],
      pass: [["reviewer", "joiner"]],
      why: "Deliver reviewed reading",
    },
    ...(includeAuditor
      ? [
          {
            id: "read-audit",
            participants: ["reader", "auditor"],
            writers: ["reader", "auditor"],
            ask: [],
            pass: [["reader", "auditor"]] as [string, string][],
            why: "Run parallel figure audit",
          },
          {
            id: "audit-join",
            participants: ["auditor", "joiner"],
            writers: ["auditor", "joiner"],
            ask: [],
            pass: [["auditor", "joiner"]] as [string, string][],
            why: "Join audited figures",
          },
        ]
      : []),
    {
      id: "join-read-back",
      participants: ["joiner", "reader"],
      writers: ["joiner", "reader"],
      ask: [],
      pass: [["joiner", "reader"]],
      back: [{ pair: ["joiner", "reader"], rounds: 2, control: "fixed" }],
      why: "Request re-read if checks disagree",
    },
    {
      id: "collect",
      participants: ["joiner", "collector"],
      writers: ["joiner", "collector"],
      ask: [],
      pass: [["joiner", "collector"]],
      why: "Deliver verified page",
    },
  ];
  return {
    participants,
    threads,
    entry_points: ["feeder"],
    exit_points: ["collector"],
    why_entry_exit: "Feeder submits pages and Collector gathers verified OCR",
    load_balancing: [
      {
        queue: "ocr-pages",
        members: includeAuditor
          ? ["reader", "reviewer", "auditor", "joiner"]
          : ["reader", "reviewer", "joiner"],
        scaling: { mode: "dynamic" },
        completion_criteria: "Each page is read, reviewed, and joined",
        why: "Isolate each OCR page in its own internal topology",
      },
    ],
  };
}

test("Graph View expands only the selected Work Queue item with pinned revision, participants, history, and outputs", async ({
  page,
}) => {
  const rev1Doc = ocrRevisionDoc(false);
  const rev2Doc = ocrRevisionDoc(true);
  await open(page, {
    ...snapshot,
    topology: { revision: 2, document: rev2Doc },
    work_queues: [
      {
        queue: "ocr-pages",
        current_wave: "wave-2",
        total: 3,
        pending: 1,
        running: 1,
        waiting_outage: 0,
        completed: 1,
        failed: 0,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: 2,
        max_concurrency: 2,
        capacity_waiting: true,
        circuit_broken: false,
        items: [
          {
            item_id: "page-01",
            wave: "wave-1",
            wave_name: "OCR Batch",
            status: "running",
            attempts: 2,
            wait_reason: "Waiting for reviewer reply on req-page-1",
            revision: 1,
            output_dir: "/work/queues/ocr-pages/page-01/",
            child_task_id: "item-task-01",
            participants: [
              {
                id: "reader",
                task_id: "task-reader-01",
                status: "waiting_on_person",
                wait_reason: "Waiting on req-page-1",
              },
              {
                id: "reviewer",
                task_id: "task-reviewer-01",
                status: "running",
              },
            ],
            history: [
              {
                seq: 2,
                operation: "ask",
                from: "reader",
                to: "reviewer",
                thread: "read-review",
                request_id: "req-page-1",
                reason: "Verify table numbers",
              },
              {
                seq: 1,
                operation: "dispatch",
                to: "reader",
                thread: "feed-read",
              },
              {
                seq: 3,
                operation: "back_pass",
                from: "joiner",
                to: "reader",
                thread: "join-read-back",
                round: 1,
                reason: "Re-read blurry footer",
              },
              {
                seq: 4,
                operation: "retry",
                to: "reviewer",
                reason: "Recovered Pod restart",
              },
            ],
            topology: rev1Doc,
          },
          {
            item_id: "page-02",
            wave: "wave-2",
            wave_name: "OCR Batch",
            status: "completed",
            attempts: 1,
            revision: 2,
            output_dir: "/work/queues/ocr-pages/page-02/",
            child_task_id: "item-task-02",
            summary: "Completed page 2 with audited figures",
            acp: {
              exchange_id: "ex-page-02",
              harness: "claude-code",
              saved_files: [
                {
                  path: "/work/queues/ocr-pages/page-02/page-02.md",
                  sha256: "abcdef1234567890abcdef",
                  bytes: 1280,
                },
              ],
            },
            participants: [
              { id: "reader", status: "completed" },
              { id: "reviewer", status: "completed" },
              { id: "auditor", status: "completed" },
              { id: "joiner", status: "completed" },
            ],
            history: [
              {
                seq: 1,
                operation: "dispatch",
                to: "reader",
                thread: "feed-read",
              },
              {
                seq: 2,
                operation: "reply",
                from: "reviewer",
                to: "reader",
                thread: "read-review",
                request_id: "req-page-2",
              },
              {
                seq: 3,
                operation: "join",
                from: "auditor",
                to: "joiner",
                thread: "audit-join",
              },
              {
                seq: 4,
                operation: "complete",
                from: "joiner",
                to: "collector",
                thread: "collect",
              },
            ],
            topology: rev2Doc,
          },
        ],
      },
    ],
  });

  const badge = page.getByRole("button", { name: /Work Queue: ocr-pages/ });
  await expect(badge).toContainText("1/3");
  await expect(badge).toContainText("Running 1");
  await expect(badge).toContainText("Concurrency 2/2");
  await expect(badge).toContainText("Capacity waiting");

  await badge.click();
  const panel = page.getByRole("region", { name: "Work Queue · ocr-pages" });
  await expect(panel).toContainText("OCR Batch (wave-1)");
  await expect(panel).toContainText("OCR Batch (wave-2)");
  await expect(panel).toContainText("Attempts: 2");
  await expect(panel).toContainText("Revision 1 (pinned)");
  await expect(panel).toContainText(
    "Waiting: Waiting for reviewer reply on req-page-1",
  );
  await expect(
    page.getByRole("region", { name: "Work Queue item details · page-01" }),
  ).toHaveCount(0);

  await panel.getByRole("button", { name: "page-01 Expand item" }).click();
  const page1Details = page.getByRole("region", {
    name: "Work Queue item details · page-01",
  });
  await expect(page1Details).toBeVisible();
  await expect(
    page.getByRole("region", { name: "Work Queue item details · page-02" }),
  ).toHaveCount(0);
  await expect(page1Details).toContainText("Item Topology (Revision 1)");
  await expect(page1Details).toContainText("task-reader-01");
  await expect(page1Details).toContainText("Request: req-page-1");
  await expect(page1Details).toContainText("Round 1");
  await expect(page1Details).toContainText("Recovered Pod restart");
  await expect(page1Details).toContainText("Back Pass · ×2 · Fixed");

  await panel.getByRole("button", { name: "page-02 Expand item" }).click();
  await expect(page1Details).toHaveCount(0);
  const page2Details = page.getByRole("region", {
    name: "Work Queue item details · page-02",
  });
  await expect(page2Details).toBeVisible();
  await expect(page2Details).toContainText("Item Topology (Revision 2)");
  await expect(page2Details).toContainText("Joins: joiner");
  await expect(page2Details).toContainText(
    "Completed page 2 with audited figures",
  );
  await expect(page2Details).toContainText("page-02.md (1280 B");
});

test("Replay reconstructs Work Queue revision changes and hides unauthorized stale historical data", async ({
  page,
}) => {
  const rev1Doc = ocrRevisionDoc(false);
  const rev2Doc = ocrRevisionDoc(true);
  const snapRev1: Snapshot = {
    ...snapshot,
    topology: { revision: 1, document: rev1Doc },
    work_queues: [
      {
        queue: "ocr-pages",
        current_wave: "wave-1",
        total: 1,
        pending: 0,
        running: 1,
        waiting_outage: 0,
        completed: 0,
        failed: 0,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: 1,
        max_concurrency: 2,
        capacity_waiting: true,
        circuit_broken: false,
        items: [
          {
            item_id: "page-01",
            wave: "wave-1",
            wave_name: "OCR Batch",
            status: "running",
            attempts: 1,
            wait_reason: "Waiting for Pod capacity",
            revision: 1,
            output_dir: "/work/queues/ocr-pages/page-01/",
            participants: [{ id: "reader", status: "running" }],
            history: [
              {
                seq: 1,
                operation: "wait",
                to: "reader",
                reason: "Waiting for Pod capacity",
              },
            ],
            topology: rev1Doc,
          },
        ],
      },
    ],
  };
  const snapRev2Mixed: Snapshot = {
    ...snapshot,
    topology: { revision: 2, document: rev2Doc },
    work_queues: [
      {
        queue: "ocr-pages",
        current_wave: "wave-2",
        total: 2,
        pending: 0,
        running: 2,
        waiting_outage: 0,
        completed: 0,
        failed: 0,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: 2,
        max_concurrency: 2,
        capacity_waiting: false,
        circuit_broken: false,
        items: [
          {
            item_id: "page-01",
            wave: "wave-1",
            wave_name: "OCR Batch",
            status: "running",
            attempts: 2,
            wait_reason: "Waiting for reviewer reply (req-r1)",
            revision: 1,
            output_dir: "/work/queues/ocr-pages/page-01/",
            participants: [
              { id: "reader", status: "waiting_on_person" },
              { id: "reviewer", status: "running" },
            ],
            history: [
              {
                seq: 1,
                operation: "dispatch",
                to: "reader",
                thread: "feed-read",
              },
              {
                seq: 2,
                operation: "ask",
                from: "reader",
                to: "reviewer",
                thread: "read-review",
                request_id: "req-r1",
              },
            ],
            topology: rev1Doc,
          },
          {
            item_id: "page-02",
            wave: "wave-2",
            wave_name: "OCR Batch",
            status: "running",
            attempts: 1,
            revision: 2,
            output_dir: "/work/queues/ocr-pages/page-02/",
            topology: rev2Doc,
          },
        ],
      },
    ],
  };
  const snapRev2Done: Snapshot = {
    ...snapshot,
    topology: { revision: 2, document: rev2Doc },
    work_queues: [
      {
        queue: "ocr-pages",
        current_wave: "wave-2",
        total: 2,
        pending: 0,
        running: 0,
        waiting_outage: 0,
        completed: 2,
        failed: 0,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: 0,
        max_concurrency: 2,
        capacity_waiting: false,
        circuit_broken: false,
        items: [
          {
            item_id: "page-01",
            wave: "wave-1",
            wave_name: "OCR Batch",
            status: "completed",
            attempts: 2,
            revision: 1,
            output_dir: "/work/queues/ocr-pages/page-01/",
            summary: "Page 1 verified on rev 1",
            topology: rev1Doc,
          },
          {
            item_id: "page-02",
            wave: "wave-2",
            wave_name: "OCR Batch",
            status: "completed",
            attempts: 1,
            revision: 2,
            output_dir: "/work/queues/ocr-pages/page-02/",
            summary: "Page 2 audited on rev 2",
            topology: rev2Doc,
          },
        ],
      },
    ],
  };

  await open(page, snapRev2Done);
  let mode: "full" | "redacted" | "denied" = "full";
  await page.route("**/api/threads/thread-one/topology/history", (route) => {
    if (mode === "denied") {
      return route.fulfill({ status: 403, json: { error: "forbidden" } });
    }
    const stripQueues = (snap: Snapshot): Snapshot =>
      mode === "redacted" ? { ...snap, work_queues: [] } : snap;
    return route.fulfill({
      json: {
        started_at: "2026-01-01T00:00:00Z",
        initial: { ...snapshot, topology: null, work_queues: [] },
        events: [
          {
            id: "ev-1",
            kind: "participant_state",
            at: "2026-01-01T00:00:10Z",
            summary: "Queue item page-01 waiting for Pod capacity",
            snapshot: stripQueues(snapRev1),
          },
          {
            id: "ev-2",
            kind: "topology_update",
            at: "2026-01-01T00:00:20Z",
            summary: "Added auditor in revision 2",
            snapshot: stripQueues(snapRev2Mixed),
          },
          {
            id: "ev-3",
            kind: "verdict",
            at: "2026-01-01T00:00:30Z",
            summary: "Both waves completed",
            snapshot: stripQueues(snapRev2Done),
          },
        ],
        next_cursor: null,
      },
    });
  });

  await page.getByRole("button", { name: "Replay", exact: true }).click();
  await page.getByRole("button", { name: "Next event" }).click();
  await expect(page.getByText("Revision: 1")).toBeVisible();
  await page.getByRole("button", { name: /Work Queue: ocr-pages/ }).click();
  const panel = page.getByRole("region", { name: "Work Queue · ocr-pages" });
  await expect(panel).toContainText("Capacity waiting");
  await expect(panel).toContainText("Waiting: Waiting for Pod capacity");
  await panel.getByRole("button", { name: "page-01 Expand item" }).click();
  const details = page.getByRole("region", {
    name: "Work Queue item details · page-01",
  });
  await expect(details).toContainText("Item Topology (Revision 1)");

  await page.getByRole("button", { name: "Next event" }).click();
  await expect(page.getByText("Revision: 2")).toBeVisible();
  await expect(panel).toContainText("Concurrency 2/2");
  await expect(panel).toContainText("Revision 1 (pinned)");
  await expect(panel).toContainText("page-02");
  await expect(details).toContainText("Request: req-r1");
  await expect(details).toContainText("Waiting: Waiting for reviewer reply");

  await page.getByRole("button", { name: "Next event" }).click();
  await expect(panel).toContainText("Concurrency 0/2");
  await expect(details).toContainText("Page 1 verified on rev 1");

  await page.getByRole("button", { name: "Previous event" }).click();
  await page.getByRole("button", { name: "Previous event" }).click();
  await expect(page.getByText("Page 1 verified on rev 1")).toHaveCount(0);
  await expect(details).toContainText("Waiting for Pod capacity");

  mode = "redacted";
  await expect(details).toHaveCount(0);
  await expect(panel).toContainText("No items queued yet.");

  mode = "denied";
  await expect(page.getByRole("alert")).toContainText(
    "Your current permissions do not allow this operation.",
  );
  await expect(panel).toHaveCount(0);
});

for (const locale of ["en-US", "ja-JP"] as const) {
  test(`Graph View derives delivery counts from visible item deliveries and shows item decisions, versions, reasons, and evidence in ${locale}`, async ({
    page,
  }) => {
    const ja = locale === "ja-JP";
    const docWithAuditor = ocrRevisionDoc(true);
    await open(
      page,
      {
        ...snapshot,
        topology: { revision: 2, document: docWithAuditor },
        work_queues: [
          {
            queue: "ocr-pages",
            current_wave: "wave-1",
            total: 4,
            pending: 1,
            running: 0,
            waiting_outage: 0,
            completed: 3,
            failed: 0,
            fold_conflicts: 0,
            cancelled: 0,
            current_concurrency: 0,
            max_concurrency: 2,
            circuit_broken: false,
            items: [
              {
                item_id: "page-01",
                wave: "wave-1",
                status: "completed",
                revision: 2,
                output_dir: "/work/queues/ocr-pages/page-01/",
                deliveries: [
                  {
                    recipient: "translator",
                    state: "accepted",
                    version: 1,
                    evidence: "verified",
                  },
                  {
                    recipient: "archivist",
                    state: "on_hold",
                    version: 1,
                    reason: "unconfirmed_reply",
                    evidence: "unverifiable",
                  },
                ],
                topology: docWithAuditor,
              },
              {
                item_id: "page-02",
                wave: "wave-1",
                status: "completed",
                revision: 2,
                output_dir: "/work/queues/ocr-pages/page-02/",
                deliveries: [
                  {
                    recipient: "translator",
                    state: "accepted",
                    version: 2,
                    evidence: "verified",
                  },
                  {
                    recipient: "archivist",
                    state: "rejected",
                    version: 2,
                    reason: "mismatch",
                    evidence: "absent",
                  },
                ],
                topology: docWithAuditor,
              },
              {
                item_id: "page-03",
                wave: "wave-1",
                status: "completed",
                revision: 2,
                output_dir: "/work/queues/ocr-pages/page-03/",
                topology: docWithAuditor,
              },
            ],
          },
        ],
      },
      locale,
    );

    const badge = page.getByRole("button", {
      name: new RegExp(`${ja ? "ワークキュー" : "Work Queue"}: ocr-pages`),
    });
    await expect(badge).toContainText("3/4");
    const expectedSummary = ja
      ? "配信 4 · 受理 2 · 保留 1 · 却下 1"
      : "Deliveries 4 · Accepted 2 · On hold 1 · Rejected 1";
    await expect(badge).toContainText(ja ? "配信 4" : "Deliveries 4");
    await expect(badge).toContainText(ja ? "受理 2" : "Accepted 2");
    await expect(badge).toContainText(ja ? "保留 1" : "On hold 1");
    await expect(badge).toContainText(ja ? "却下 1" : "Rejected 1");

    await badge.click();
    const panel = page.getByRole("region", {
      name: `${ja ? "ワークキュー" : "Work Queue"} · ocr-pages`,
    });
    await expect(panel).toContainText(expectedSummary);

    const detailsTitle = ja
      ? "ワークキュー項目の詳細"
      : "Work Queue item details";
    await expect(
      page.getByRole("region", { name: `${detailsTitle} · page-01` }),
    ).toHaveCount(0);

    await panel
      .getByRole("button", {
        name: `page-01 ${ja ? "項目を展開" : "Expand item"}`,
      })
      .click();
    const page1Details = page.getByRole("region", {
      name: `${detailsTitle} · page-01`,
    });
    const page1Deliveries = page1Details.getByRole("list", {
      name: `${ja ? "配信結果" : "Deliveries"} · page-01`,
    });
    await expect(page1Deliveries).toContainText("translator");
    await expect(page1Deliveries).toContainText(ja ? "受理" : "Accepted");
    await expect(page1Deliveries).toContainText(
      ja ? "バージョン 1" : "Version 1",
    );
    await expect(page1Deliveries).toContainText(
      ja ? "問い合わせ証跡: 検証済み" : "Ask evidence: Verified",
    );
    await expect(page1Deliveries).toContainText("archivist");
    await expect(page1Deliveries).toContainText(ja ? "保留" : "On hold");
    await expect(page1Deliveries).toContainText(
      ja ? "問い合わせ証跡: 検証不可" : "Ask evidence: Unverifiable",
    );
    await expect(page1Deliveries).toContainText(
      ja ? "理由: 未確認の返信" : "Reason: Unconfirmed reply",
    );

    await panel
      .getByRole("button", {
        name: `page-02 ${ja ? "項目を展開" : "Expand item"}`,
      })
      .click();
    await expect(page1Details).toHaveCount(0);
    const page2Deliveries = page
      .getByRole("region", { name: `${detailsTitle} · page-02` })
      .getByRole("list", {
        name: `${ja ? "配信結果" : "Deliveries"} · page-02`,
      });
    await expect(page2Deliveries).toContainText(
      ja ? "バージョン 2" : "Version 2",
    );
    await expect(page2Deliveries).toContainText(ja ? "却下" : "Rejected");
    await expect(page2Deliveries).toContainText(
      ja ? "問い合わせ証跡: 該当返信なし" : "Ask evidence: Absent",
    );
    await expect(page2Deliveries).toContainText(
      ja ? "理由: 内容の不一致" : "Reason: Mismatch",
    );

    await panel
      .getByRole("button", {
        name: `page-03 ${ja ? "項目を展開" : "Expand item"}`,
      })
      .click();
    await expect(
      page.getByRole("list", {
        name: `${ja ? "配信結果" : "Deliveries"} · page-03`,
      }),
    ).toHaveCount(0);
  });
}

test("Replay reconstructs delivery holds, resolutions, and corrections by time and enforces current access after revocation", async ({
  page,
}) => {
  const docWithAuditor = ocrRevisionDoc(true);
  const frameSnapshot = (
    page1Deliveries: DeliveryView[],
    page2Deliveries: DeliveryView[],
  ): Snapshot => ({
    ...snapshot,
    topology: { revision: 2, document: docWithAuditor },
    work_queues: [
      {
        queue: "ocr-pages",
        current_wave: "wave-1",
        total: 2,
        pending: 0,
        running: 0,
        waiting_outage: 0,
        completed: 2,
        failed: 0,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: 0,
        max_concurrency: 2,
        circuit_broken: false,
        items: [
          {
            item_id: "page-01",
            wave: "wave-1",
            status: "completed",
            revision: 2,
            output_dir: "/work/queues/ocr-pages/page-01/",
            deliveries: page1Deliveries,
            topology: docWithAuditor,
          },
          {
            item_id: "page-02",
            wave: "wave-1",
            status: "completed",
            revision: 2,
            output_dir: "/work/queues/ocr-pages/page-02/",
            deliveries: page2Deliveries,
            topology: docWithAuditor,
          },
        ],
      },
    ],
  });

  const snapUndecided = frameSnapshot(
    [
      {
        recipient: "collector",
        state: "undecided",
        version: 0,
        evidence: "unverifiable",
      },
    ],
    [
      {
        recipient: "collector",
        state: "undecided",
        version: 0,
        evidence: "unverifiable",
      },
    ],
  );
  const snapHeld = frameSnapshot(
    [
      {
        recipient: "collector",
        state: "on_hold",
        version: 1,
        reason: "unconfirmed_reply",
        evidence: "unverifiable",
      },
    ],
    [
      {
        recipient: "collector",
        state: "on_hold",
        version: 1,
        reason: "unconfirmed_reply",
        evidence: "unverifiable",
      },
    ],
  );
  const snapResolved = frameSnapshot(
    [
      {
        recipient: "collector",
        state: "accepted",
        version: 2,
        evidence: "verified",
      },
    ],
    [
      {
        recipient: "collector",
        state: "on_hold",
        version: 1,
        reason: "unconfirmed_reply",
        evidence: "unverifiable",
      },
    ],
  );
  const snapCorrected = frameSnapshot(
    [
      {
        recipient: "collector",
        state: "rejected",
        version: 3,
        reason: "mismatch",
        evidence: "verified",
      },
    ],
    [
      {
        recipient: "collector",
        state: "on_hold",
        version: 1,
        reason: "unconfirmed_reply",
        evidence: "unverifiable",
      },
    ],
  );

  await open(page, snapCorrected);
  let mode: "full" | "evidence_revoked" | "denied" = "full";
  const projectSnapshot = (snap: Snapshot): Snapshot =>
    mode === "evidence_revoked"
      ? {
          ...snap,
          work_queues: snap.work_queues?.map((queue) => ({
            ...queue,
            items: queue.items.map((item) => ({
              ...item,
              deliveries: item.deliveries?.map((d) => ({
                recipient: d.recipient,
                state: d.state,
                version: d.version,
                evidence: "unverifiable",
              })),
            })),
          })),
        }
      : snap;

  await page.route("**/api/threads/thread-one/topology/history", (route) => {
    if (mode === "denied") {
      return route.fulfill({ status: 403, json: { error: "forbidden" } });
    }
    return route.fulfill({
      json: {
        started_at: "2026-01-01T00:00:00Z",
        initial: { ...snapshot, topology: null, work_queues: [] },
        events: [
          {
            id: "ev-0",
            kind: "participant_state",
            at: "2026-01-01T00:00:05Z",
            summary: "Delivered both pages to collector",
            snapshot: projectSnapshot(snapUndecided),
          },
          {
            id: "ev-1",
            kind: "participant_state",
            at: "2026-01-01T00:00:10Z",
            summary: "Collector held both pages",
            snapshot: projectSnapshot(snapHeld),
          },
          {
            id: "ev-2",
            kind: "participant_state",
            at: "2026-01-01T00:00:20Z",
            summary: "Collector accepted page-01",
            snapshot: projectSnapshot(snapResolved),
          },
          {
            id: "ev-3",
            kind: "verdict",
            at: "2026-01-01T00:00:30Z",
            summary: "Collector corrected page-01 to rejected",
            snapshot: projectSnapshot(snapCorrected),
          },
        ],
        next_cursor: null,
      },
    });
  });

  await page.getByRole("button", { name: "Replay", exact: true }).click();
  await page.getByRole("button", { name: "Next event" }).click();
  await page.getByRole("button", { name: /Work Queue: ocr-pages/ }).click();
  const panel = page.getByRole("region", { name: "Work Queue · ocr-pages" });
  await expect(panel).toContainText(
    "Deliveries 2 · Accepted 0 · On hold 0 · Rejected 0 · Undecided 2",
  );
  await panel.getByRole("button", { name: "page-01 Expand item" }).click();
  const details = page.getByRole("region", {
    name: "Work Queue item details · page-01",
  });
  await expect(details).toContainText("Undecided");
  await expect(details).toContainText("Version 0");
  await expect(details).toContainText("Ask evidence: Unverifiable");

  await page.getByRole("button", { name: "Next event" }).click();
  await expect(panel).toContainText(
    "Deliveries 2 · Accepted 0 · On hold 2 · Rejected 0",
  );
  await expect(details).toContainText("On hold");
  await expect(details).toContainText("Version 1");
  await expect(details).toContainText("Reason: Unconfirmed reply");

  await page.getByRole("button", { name: "Next event" }).click();
  await expect(panel).toContainText(
    "Deliveries 2 · Accepted 1 · On hold 1 · Rejected 0",
  );
  await expect(details).toContainText("Accepted");
  await expect(details).toContainText("Version 2");
  await expect(details).toContainText("Ask evidence: Verified");
  await expect(details).not.toContainText("Unconfirmed reply");

  await page.getByRole("button", { name: "Next event" }).click();
  await expect(panel).toContainText(
    "Deliveries 2 · Accepted 0 · On hold 1 · Rejected 1",
  );
  await expect(details).toContainText("Rejected");
  await expect(details).toContainText("Version 3");
  await expect(details).toContainText("Reason: Mismatch");

  await page.getByRole("button", { name: "Previous event" }).click();
  await expect(panel).toContainText(
    "Deliveries 2 · Accepted 1 · On hold 1 · Rejected 0",
  );
  await expect(details).toContainText("Accepted");
  await expect(details).toContainText("Version 2");
  await expect(details).not.toContainText("Rejected");
  await expect(details).not.toContainText("Mismatch");

  await page.getByRole("button", { name: "Previous event" }).click();
  await expect(panel).toContainText(
    "Deliveries 2 · Accepted 0 · On hold 2 · Rejected 0",
  );
  await expect(details).toContainText("On hold");
  await expect(details).toContainText("Version 1");
  await expect(details).toContainText("Reason: Unconfirmed reply");

  mode = "evidence_revoked";
  await expect(details).not.toContainText("Unconfirmed reply");
  await expect(details).toContainText("On hold");
  await expect(details).toContainText("Version 1");
  await expect(details).toContainText("Ask evidence: Unverifiable");

  mode = "denied";
  await expect(page.getByRole("alert")).toContainText(
    "Your current permissions do not allow this operation.",
  );
  await expect(panel).toHaveCount(0);
});

test("Graph View displays Judgment Hold, resumption, and evidence verification per item under isolation", async ({
  page,
}) => {
  const revDoc = ocrRevisionDoc(false);
  await open(page, {
    ...snapshot,
    topology: { revision: 1, document: revDoc },
    work_queues: [
      {
        queue: "ocr-pages",
        current_wave: "wave-1",
        total: 2,
        pending: 1,
        running: 1,
        waiting_outage: 0,
        completed: 0,
        failed: 0,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: 1,
        max_concurrency: 1,
        circuit_broken: false,
        items: [
          {
            item_id: "page-01",
            wave: "wave-1",
            wave_name: "OCR Batch",
            status: "pending",
            attempts: 1,
            wait_reason: "Waiting for access decision",
            revision: 1,
            output_dir: "/work/queues/ocr-pages/page-01/",
            child_task_id: "item-task-01",
            participants: [
              { id: "reader", status: "completed" },
              { id: "reviewer", status: "completed" },
            ],
            history: [
              {
                seq: 1,
                operation: "dispatch",
                to: "reader",
                thread: "feed-read",
              },
              {
                seq: 2,
                operation: "evidence_checked",
                reason: "1/2 verified; 1 unavailable",
              },
              {
                seq: 3,
                operation: "judgment_hold",
                reason: "Waiting for access decision",
              },
            ],
            topology: revDoc,
          },
          {
            item_id: "page-02",
            wave: "wave-1",
            wave_name: "OCR Batch",
            status: "running",
            attempts: 1,
            revision: 1,
            output_dir: "/work/queues/ocr-pages/page-02/",
            child_task_id: "item-task-02",
            participants: [{ id: "reader", status: "running" }],
            history: [
              {
                seq: 1,
                operation: "dispatch",
                to: "reader",
                thread: "feed-read",
              },
              {
                seq: 2,
                operation: "judgment_hold",
                reason: "Waiting for source node",
              },
              {
                seq: 3,
                operation: "judgment_resumed",
                reason: "Source node answered",
              },
              {
                seq: 4,
                operation: "evidence_checked",
                reason: "2/2 verified",
              },
            ],
            topology: revDoc,
          },
        ],
      },
    ],
  });

  const badge = page.getByRole("button", { name: /Work Queue: ocr-pages/ });
  await expect(badge).toContainText("0/2");
  await expect(badge).toContainText("Judgment hold 1");
  await badge.click();

  const panel = page.getByRole("region", { name: "Work Queue · ocr-pages" });
  await expect(panel).toContainText("Judgment hold: 1");
  await expect(panel).toContainText(
    "Evidence verification: 1/2 verified; 1 unavailable",
  );
  await expect(panel).toContainText("Judgment resumed: Source node answered");
  await expect(panel).toContainText("Evidence verification: 2/2 verified");

  await panel.getByRole("button", { name: "page-01 Expand item" }).click();
  const page1Details = page.getByRole("region", {
    name: "Work Queue item details · page-01",
  });
  await expect(page1Details).toContainText(
    "Judgment hold: Waiting for access decision",
  );
  await expect(page1Details).toContainText(
    "Evidence verification: 1/2 verified; 1 unavailable",
  );
  const page1History = page1Details.getByRole("list", {
    name: "Item history · page-01",
  });
  await expect(page1History).toContainText("Evidence checked");
  await expect(page1History).toContainText("Judgment hold");
  await expect(page1History).not.toContainText("Judgment resumed");

  await panel.getByRole("button", { name: "page-02 Expand item" }).click();
  const page2Details = page.getByRole("region", {
    name: "Work Queue item details · page-02",
  });
  await expect(page2Details).toContainText(
    "Judgment resumed: Source node answered",
  );
  await expect(page2Details).toContainText(
    "Evidence verification: 2/2 verified",
  );
  await expect(page2Details).not.toContainText("Waiting for access decision");
  const page2History = page2Details.getByRole("list", {
    name: "Item history · page-02",
  });
  await expect(page2History).toContainText("Judgment hold");
  await expect(page2History).toContainText("Judgment resumed");
  await expect(page2History).toContainText("Evidence checked");
});

test("Replay displays Judgment Hold, resumption, evidence verification, and per-item viewer redaction", async ({
  page,
}) => {
  const revDoc = ocrRevisionDoc(false);
  const makeSnap = (
    items: NonNullable<Snapshot["work_queues"]>[number]["items"],
    running: number,
    pending: number,
    completed: number,
  ): Snapshot => ({
    ...snapshot,
    topology: { revision: 1, document: revDoc },
    work_queues: [
      {
        queue: "ocr-pages",
        current_wave: "wave-1",
        total: 2,
        pending,
        running,
        waiting_outage: 0,
        completed,
        failed: 0,
        fold_conflicts: 0,
        cancelled: 0,
        current_concurrency: running,
        max_concurrency: 1,
        circuit_broken: false,
        items,
      },
    ],
  });

  const heldSnap = makeSnap(
    [
      {
        item_id: "page-01",
        wave: "wave-1",
        status: "pending",
        attempts: 1,
        wait_reason: "Waiting for access decision",
        revision: 1,
        output_dir: "/work/queues/ocr-pages/page-01/",
        child_task_id: "item-task-01",
        history: [
          {
            seq: 1,
            operation: "evidence_checked",
            reason: "1/2 verified; 1 unavailable",
          },
          {
            seq: 2,
            operation: "judgment_hold",
            reason: "Waiting for access decision",
          },
        ],
        topology: revDoc,
      },
      {
        item_id: "page-02",
        wave: "wave-1",
        status: "running",
        attempts: 1,
        revision: 1,
        output_dir: "/work/queues/ocr-pages/page-02/",
        child_task_id: "item-task-02",
        history: [
          { seq: 1, operation: "dispatch", to: "reader", thread: "feed-read" },
        ],
        topology: revDoc,
      },
    ],
    1,
    1,
    0,
  );

  const resumedSnap = makeSnap(
    [
      {
        item_id: "page-01",
        wave: "wave-1",
        status: "running",
        attempts: 1,
        revision: 1,
        output_dir: "/work/queues/ocr-pages/page-01/",
        child_task_id: "item-task-01",
        history: [
          {
            seq: 1,
            operation: "evidence_checked",
            reason: "1/2 verified; 1 unavailable",
          },
          {
            seq: 2,
            operation: "judgment_hold",
            reason: "Waiting for access decision",
          },
          {
            seq: 3,
            operation: "judgment_resumed",
            reason: "Required access restored",
          },
          {
            seq: 4,
            operation: "evidence_checked",
            reason: "2/2 verified",
          },
        ],
        topology: revDoc,
      },
      {
        item_id: "page-02",
        wave: "wave-1",
        status: "completed",
        attempts: 1,
        revision: 1,
        output_dir: "/work/queues/ocr-pages/page-02/",
        child_task_id: "item-task-02",
        summary: "Sibling page completed",
        topology: revDoc,
      },
    ],
    1,
    0,
    1,
  );

  let redactPage1 = false;
  await open(page, resumedSnap);
  await page.route("**/api/threads/thread-one/topology/history", (route) => {
    const filterItems = (snap: Snapshot): Snapshot => {
      if (!redactPage1) return snap;
      return {
        ...snap,
        work_queues: snap.work_queues?.map((q) => ({
          ...q,
          items: q.items.map((item) =>
            item.item_id === "page-01"
              ? {
                  ...item,
                  child_task_id: null,
                  wait_reason: null,
                  history: [],
                }
              : item,
          ),
        })),
      };
    };
    return route.fulfill({
      json: {
        started_at: "2026-01-01T00:00:00Z",
        initial: { ...snapshot, topology: null, work_queues: [] },
        events: [
          {
            id: "ev-hold",
            kind: "participant_state",
            at: "2026-01-01T00:00:10Z",
            summary:
              "Queue ocr-pages: 1 running, 1 pending, 1 judgment hold, 1 evidence checked",
            snapshot: filterItems(heldSnap),
          },
          {
            id: "ev-resume",
            kind: "participant_state",
            at: "2026-01-01T00:00:20Z",
            summary:
              "Queue ocr-pages: 1 running, 1 completed, 1 judgment resumed, 1 evidence checked",
            snapshot: filterItems(resumedSnap),
          },
        ],
        next_cursor: null,
      },
    });
  });

  await page.getByRole("button", { name: "Replay", exact: true }).click();
  await page.getByRole("button", { name: "Next event" }).click();

  await expect(
    page.getByRole("status").filter({ hasText: "Queue ocr-pages" }),
  ).toContainText("1 judgment hold, 1 evidence checked");
  const badge = page.getByRole("button", { name: /Work Queue: ocr-pages/ });
  await expect(badge).toContainText("Judgment hold 1");
  await badge.click();
  const panel = page.getByRole("region", { name: "Work Queue · ocr-pages" });
  await expect(panel).toContainText("Judgment hold: 1");
  await panel.getByRole("button", { name: "page-01 Expand item" }).click();
  const page1Details = page.getByRole("region", {
    name: "Work Queue item details · page-01",
  });
  await expect(page1Details).toContainText(
    "Judgment hold: Waiting for access decision",
  );
  await expect(page1Details).toContainText(
    "Evidence verification: 1/2 verified; 1 unavailable",
  );

  await page.getByRole("button", { name: "Next event" }).click();
  await expect(
    page.getByRole("status").filter({ hasText: "Queue ocr-pages" }),
  ).toContainText("1 judgment resumed, 1 evidence checked");
  await expect(badge).not.toContainText("Judgment hold");
  await expect(panel).not.toContainText("Judgment hold: 1");
  await expect(page1Details).toContainText(
    "Judgment resumed: Required access restored",
  );
  await expect(page1Details).toContainText(
    "Evidence verification: 2/2 verified",
  );
  await expect(panel).toContainText("Sibling page completed");

  // Revoking access to page-01 hides its hold/resumption/evidence details while keeping page-02 visible.
  redactPage1 = true;
  await page.getByRole("button", { name: "Previous event" }).click();
  await expect(badge).not.toContainText("Judgment hold");
  await expect(panel).not.toContainText("Waiting for access decision");
  await expect(panel).not.toContainText("1/2 verified");
  await expect(panel).toContainText("page-02");
});
