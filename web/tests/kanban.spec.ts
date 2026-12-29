import { expect, test } from "@playwright/test";
import { setup } from "./collaboration-fixture";

test("a saved Graph View link opens the Node Kanban", async ({ page }) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/graph?channel=thread-one&focus=retired");
  await expect(page).toHaveURL(/\/kanban$/);
  await expect(
    page.getByRole("heading", { name: "Kanban", exact: true }),
  ).toBeVisible();
});

const card = (
  number: number,
  title: string,
  column: string,
  ending: string | null = null,
) => ({
  thread_id: `thread-${number}`,
  number,
  title,
  column,
  ending,
  conducted: false,
  participant_count: 3,
  why: "Independent review",
  requester: "Alice",
  open_questions: 2,
  open_approvals: 1,
  interventions:
    column === "doing"
      ? [
          {
            intervention_id: "cba3193b-2dc8-458c-8493-e46bb3dadc80",
            kind: "context_unreducible",
            origin: "system",
            protection: "none",
            resolvers: ["run_control", "conductor"],
          },
        ]
      : [],
  tasks_by_status: { RUNNING: 3 },
  last_changed_at: "2026-09-22T10:00:00Z",
  closed_at: null,
});

test("an idle board moves a Card and updates its Duty stack together", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  await page.clock.install();
  const empty = { cards: [], next_cursor: null };
  let waiting = false;
  let reads = 0;
  await page.route("**/api/nodes/default-node/kanban", (route) => {
    reads++;
    const report = {
      ...card(20, "Daily report", waiting ? "your_turn" : "doing"),
      open_questions: 0,
      open_approvals: waiting ? 1 : 0,
      interventions: [],
    };
    const current = { cards: [report], next_cursor: null };
    return route.fulfill({
      json: {
        duty_stacks: { "daily-report": [report] },
        planning: empty,
        your_turn: waiting ? current : empty,
        doing: waiting ? empty : current,
        stuck: empty,
        ended: empty,
      },
    });
  });

  await page.goto("/kanban");
  const doing = page.getByRole("region", { name: "Doing" });
  const turn = page.getByRole("region", { name: "Your turn" });
  const stack = page.locator("details").filter({ hasText: "daily-report" });
  await stack.getByText(/daily-report \(1\)/).click();
  await expect(stack).toContainText("Doing");
  await expect(doing).toContainText("Daily report");
  await expect(doing).toContainText("Open approvals · 0");
  expect(reads).toBe(1);

  waiting = true;
  await page.clock.fastForward(5000);
  await expect(turn).toContainText("Daily report");
  await expect(turn).toContainText("Open approvals · 1");
  await expect(doing).not.toContainText("Daily report");
  await expect(stack).toContainText("Your turn");
  expect(reads).toBe(2);
});

test("five named columns show Card facts and page independently", async ({
  page,
}) => {
  await setup(page, { subject: true, locale: "en-US" });
  const requests: string[] = [];
  await page.route("**/api/nodes/default-node/kanban*", (route) => {
    const { search, searchParams } = new URL(route.request().url());
    requests.push(search);
    return route.fulfill({
      json: {
        duty_stacks: { "daily-report": [card(20, "Daily report", "doing")] },
        planning: { cards: [], next_cursor: null },
        your_turn: { cards: [], next_cursor: null },
        doing: searchParams.has("doing")
          ? { cards: [card(5, "Second page", "doing")], next_cursor: null }
          : { cards: [card(12, "First page", "doing")], next_cursor: 12 },
        stuck: { cards: [], next_cursor: null },
        ended: searchParams.has("ended")
          ? {
              cards: [card(2, "Deferred", "ended", "abandoned")],
              next_cursor: null,
            }
          : {
              cards: [
                {
                  ...card(16, "Released", "ended", "completed"),
                  has_tainted_deliverables: true,
                },
                card(13, "Stopped", "ended", "cancelled"),
              ],
              next_cursor: 13,
            },
      },
    });
  });
  await page.goto("/kanban");
  for (const name of ["Planning", "Your turn", "Doing", "Stuck", "Ended"]) {
    const region = page.getByRole("region", { name, exact: true });
    await region.focus();
    await expect(region).toBeFocused();
  }
  await page.getByText(/daily-report \(1\)/).click();
  await expect(
    page.getByRole("button", { name: "T-20 Daily report" }),
  ).toBeVisible();
  const doing = page.getByRole("region", { name: "Doing" });
  for (const text of [
    "T-12",
    "Participants · 3",
    "Independent review",
    "Requester · Alice",
    "Open questions · 2",
    "Open approvals · 1",
    "Open interventions · 1",
    "Running 3",
  ])
    await expect(doing).toContainText(text);
  await expect(doing.locator("time")).toHaveAttribute(
    "datetime",
    "2026-09-22T10:00:00Z",
  );
  const ended = page.getByRole("region", { name: "Ended" });
  await expect(ended.getByText("Completed", { exact: true })).toBeVisible();
  await expect(ended.getByText("Cancelled", { exact: true })).toBeVisible();
  await expect(
    ended.getByRole("listitem").filter({ hasText: "Released" }),
  ).toContainText("Has a result that needs correction");
  await expect(
    ended.getByRole("listitem").filter({ hasText: "Stopped" }),
  ).not.toContainText("Has a result that needs correction");
  await doing.getByRole("button", { name: "Load more cards" }).click();
  await expect(doing).toContainText("Second page");
  await ended.getByRole("button", { name: "Load more cards" }).click();
  await expect(ended.getByText("Abandoned", { exact: true })).toBeVisible();
  await expect(doing).toContainText("First page");
  await expect(doing).toContainText("Second page");
  expect(requests).toEqual(["", "?doing=12", "?ended=13"]);
});

for (const conducted of [false, true]) {
  test(`opening a ${conducted ? "conducted" : "direct"} Card keeps its Thread exchange and reference`, async ({
    page,
    context,
  }) => {
    await setup(page, { subject: true, locale: "en-US" });
    if (!conducted) await page.setViewportSize({ width: 390, height: 844 });
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    const empty = { cards: [], next_cursor: null };
    await page.route("**/api/nodes/default-node/kanban", (route) =>
      route.fulfill({
        json: {
          planning: empty,
          your_turn: empty,
          stuck: empty,
          ended: empty,
          doing: {
            cards: [
              {
                ...card(24, "Research", "doing"),
                thread_id: "thread-one",
                conducted,
              },
            ],
            next_cursor: null,
          },
        },
      }),
    );
    await page.route("**/api/threads/thread-one/topology", (route) =>
      route.fulfill({
        json: {
          conducted: true,
          conductor: null,
          topology: null,
          participants: [],
        },
      }),
    );
    await page.goto("/kanban");
    await page.getByRole("button", { name: "T-24 Research" }).click();
    await expect(page).toHaveURL(/collaboration\?channel=thread-one/);
    await expect(
      page.getByText("Evidence is ready to review.", { exact: true }).first(),
    ).toBeVisible();
    await page.getByRole("tab", { name: "Graph View" }).click();
    await expect(
      page.getByText(conducted ? "Conductor" : "This Thread has no Conductor."),
    ).toBeVisible();
    await page.getByRole("button", { name: "Copy reference" }).click();
    expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(
      "@T-24",
    );
    await page.reload();
    await expect(
      page.getByRole("button", { name: "Copy reference" }),
    ).toBeVisible();
  });
}

test("the administrator context never requests Node cards", async ({
  page,
}) => {
  await setup(page, { administrator: true, locale: "en-US" });
  const reads: string[] = [];
  page.on("request", (request) => {
    if (
      new URL(request.url()).pathname.endsWith("/kanban") &&
      request.resourceType() === "fetch"
    )
      reads.push(request.url());
  });
  await page.goto("/graph");
  await expect(page).toHaveURL(/\/kanban$/);
  await expect(
    page.getByText(
      "Tenant content is not available to a Deployment Administrator.",
    ),
  ).toBeVisible();
  await expect(
    page.getByRole("heading", { name: "Kanban", exact: true }),
  ).toHaveCount(0);
  expect(reads).toEqual([]);
});

test("Completion Review binds each human decision to the displayed revision", async ({
  page,
}) => {
  const review = { review_id: "r1", status: "pending", thread_revision: 17 };
  const outcome_summary = {
    card_number: 14,
    root_task_id: "root",
    root_task_revision: 8,
    completion_review_enabled: true,
    goal: "Balance the ledger",
    file_deltas: { added: 1, modified: 0, deleted: 0 },
    evidence: { passed: 1, failed: 0, pending: 0 },
    completion_review: review,
  };
  const threadCard = { card_number: 14, conducted: false, outcome_summary };
  await setup(page, { subject: true, locale: "en-US", threadCard });
  const decisions: unknown[] = [];
  await page.route("**/api/completion-reviews", (route) =>
    route.fulfill({
      json:
        decisions.length === 2
          ? []
          : [
              {
                review_id: "r1",
                thread_id: "thread-one",
                title: "Ledger",
                node: "default-node",
                outcome_summary,
              },
            ],
    }),
  );
  await page.route("**/api/completion-reviews/r1/decide", (route) => {
    decisions.push(route.request().postDataJSON());
    if (decisions.length === 1) {
      review.status = "conflict";
      return route.fulfill({
        status: 409,
        json: { error: "Space Base changed" },
      });
    }
    return route.fulfill({ json: { ...review, status: "changes_requested" } });
  });
  await page.goto("/collaboration?channel=thread-one");
  const header = page.locator("header").filter({ hasText: "Card outcome" });
  await header.locator("summary").filter({ hasText: "Card outcome" }).click();
  await expect(header).toContainText("Balance the ledger");
  await header.getByRole("button", { name: "Approve completion" }).click();
  await expect
    .poll(() => decisions[0])
    .toEqual({ expected_revision: 17, action: "approve" });
  await page.getByRole("button", { name: /Decisions/ }).click();
  const queue = page.getByRole("dialog");
  await expect(queue).toContainText("Space Base conflict");
  await expect(
    queue.getByRole("button", { name: "Approve completion" }),
  ).toHaveCount(0);
  const send = queue.getByRole("button", { name: "Request changes" });
  await expect(send).toBeDisabled();
  await queue
    .getByLabel("Feedback for requested changes")
    .fill(" Check totals ");
  await send.click();
  await expect
    .poll(() => decisions[1])
    .toEqual({
      expected_revision: 17,
      action: "request_changes",
      feedback: "Check totals",
    });
  await expect(send).toHaveCount(0);
});
