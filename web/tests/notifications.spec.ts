import { expect, test, type Page } from "@playwright/test";
import type { State } from "../src/types";
import { NOTICE_INTERVAL } from "../src/notifications/model";
import { setup } from "./collaboration-fixture";

async function stateAfterLoad(page: Page) {
  await expect(
    page.getByRole("textbox", { name: "Message", exact: true }),
  ).toBeVisible();
  const data: State = await page.evaluate(() =>
    fetch("/api/state").then((response) => response.json()),
  );
  await page.route("**/api/state**", (route) => route.fulfill({ json: data }));
  return data;
}

function addRequest(data: State, id: string, prompt: string) {
  data.human_requests.push({
    ...data.human_requests[0],
    id,
    thread_id: "thread-two",
    run_id: "run-1",
    kind: "APPROVAL_REQUIRED",
    prompt,
    response: null,
  });
}

// The dashboard re-reads state on window focus rather than on a short poll (#664).
async function refreshState(page: Page) {
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
}

async function nextToast(page: Page) {
  await refreshState(page);
  await page.clock.runFor(5500);
  await expect
    .poll(async () => {
      await page.clock.runFor(250);
      return page.locator(".intent-toast").count();
    })
    .toBe(1);
  await expect(page.locator(".intent-toast-open")).toBeVisible();
}

test("an older task completing emits one notice from the visible event", async ({
  page,
}) => {
  await page.clock.install();
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/collaboration?channel=thread-one");
  const data = await stateAfterLoad(page);
  const old = {
    ...data.tasks[0],
    id: "old-task",
    title: "Older task",
    thread_id: "older-thread",
    status: "COMPLETED",
    revision: 42,
  };
  data.tasks = data.tasks.filter((task) => task.id !== old.id);
  data.events.push({
    id: "completion-event",
    sequence: 123456,
    kind: "task.completed",
    thread_id: old.thread_id,
    node: data.threads[0].node,
    created_at: new Date().toISOString(),
    data: { task: old },
  });
  await nextToast(page);
  await expect(page.locator(".intent-toast-open")).toContainText("Older task");
  await refreshState(page);
  await page.clock.runFor(6000);
  await expect(page.locator(".intent-toast")).toHaveCount(0);
});

test("Duty completions from state and events appear only in the bell", async ({
  page,
}) => {
  await page.clock.install();
  const { passAnswerDeadline } = await setup(page, {
    subject: true,
    locale: "en-US",
  });
  passAnswerDeadline();
  await page.route("**/api/duties/notices", (route) =>
    route.fulfill({ json: { stopped: [], scheduled_tasks: [] } }),
  );
  await page.goto("/collaboration?channel=thread-one");
  const data = await stateAfterLoad(page);
  const toasts: string[] = [];
  await page.exposeFunction("recordToast", (title: string) =>
    toasts.push(title),
  );
  await page.evaluate(() => {
    const observer = new MutationObserver(() => {
      const toast = document.querySelector(".intent-toast-open");
      if (toast?.textContent)
        void (
          window as unknown as { recordToast: (text: string) => Promise<void> }
        ).recordToast(toast.textContent);
    });
    observer.observe(document.body, { childList: true, subtree: true });
  });
  const completed = {
    ...data.tasks[0],
    status: "COMPLETED" as const,
    revision: data.tasks[0].revision + 1,
    started_by_duty: "duty-digest",
  };
  data.tasks[0] = completed;
  data.events.push({
    id: "duty-completion-event",
    sequence: 123456,
    kind: "task.completed",
    thread_id: completed.thread_id,
    node: data.threads[0].node,
    created_at: new Date().toISOString(),
    data: {
      task: { ...completed, id: "event-only-task", title: "Duty digest" },
    },
  });
  await refreshState(page);
  // Wait for the bell's unread indicator before advancing the toast timer.
  const bell = page.getByRole("button", { name: "Notifications", exact: true });
  await expect(bell.locator(".bg-brand-mark")).toBeVisible();
  await page.clock.runFor(NOTICE_INTERVAL + 5500);
  expect(toasts).toEqual([]);
  await bell.click();
  const center = page.locator(".intent-notifications");
  await expect(center).toContainText(completed.title);
  await expect(center).toContainText("Duty digest");
});

test("a notice opens an older task through its thread snapshot", async ({
  page,
}) => {
  await page.clock.install();
  await setup(page, { subject: true, locale: "en-US" });
  await page.goto("/collaboration?channel=thread-one");
  const data = await stateAfterLoad(page);
  const thread = {
    ...data.threads[0],
    id: "older-thread",
    title: "Older thread",
  };
  const task = {
    ...data.tasks[0],
    id: "old-task",
    title: "Older task",
    thread_id: thread.id,
    status: "COMPLETED" as const,
    revision: 42,
  };
  await page.route("**/api/threads/older-thread", (route) =>
    route.fulfill({
      json: {
        thread,
        tasks: [task],
        artifacts: [],
        events: [],
        messages: [],
      },
    }),
  );
  data.events.push({
    id: "completion-event",
    sequence: 123456,
    kind: "task.completed",
    thread_id: thread.id,
    node: thread.node,
    created_at: new Date().toISOString(),
    data: { task },
  });
  await nextToast(page);
  await page.locator(".intent-toast-open").click();
  await expect(page).toHaveURL(/channel=older-thread/);
  await expect(
    page.getByRole("dialog").getByRole("heading", { name: "Older task" }),
  ).toBeVisible();
});

for (const width of [1440, 390]) {
  test(`quiet baseline and actionable approval toast at ${width}px`, async ({
    page,
  }, testInfo) => {
    await page.setViewportSize({ width, height: 1000 });
    await page.clock.install();
    const { errors, submissions } = await setup(page, {
      subject: true,
      locale: "ja-JP",
    });
    if (width === 390)
      await page.addInitScript(() =>
        localStorage.setItem("aidash-theme", "dark"),
      );
    await page.goto("/graph?channel=thread-one&focus=old-selection");
    await expect(
      page.getByRole("heading", { name: "カンバン", exact: true }),
    ).toBeVisible();
    const data: State = await page.evaluate(() =>
      fetch("/api/state").then((response) => response.json()),
    );
    await page.route("**/api/state**", (route) =>
      route.fulfill({ json: data }),
    );
    await page.clock.runFor(10_000);
    await expect(page.locator(".intent-toast")).toHaveCount(0);
    addRequest(data, "approval-new", "リリースの実行を承認してください。");
    await nextToast(page);
    await expect(page.locator(".intent-toast-open")).toContainText(
      "承認が必要です",
    );
    const bounds = await page.locator(".intent-toast").boundingBox();
    expect(bounds!.x).toBeGreaterThanOrEqual(0);
    expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(width);
    await page.screenshot({
      path: testInfo.outputPath("actionable-toast.png"),
      animations: "disabled",
      fullPage: true,
    });
    const open = page.locator(".intent-toast-open");
    if (width === 1440) {
      await open.focus();
      await page.keyboard.press("Enter");
    } else await open.click();
    await expect(page).toHaveURL(/\/collaboration\?channel=thread-two$/);
    await expect(page.getByRole("dialog")).toHaveCount(1);
    await expect(page.getByRole("dialog")).toContainText(
      "リリースの実行を承認してください。",
    );
    expect(submissions).toEqual([]);
    expect(errors).toEqual([]);
  });
}

test("bursts produce one summary and each notification opens its exact task or request", async ({
  page,
}) => {
  await page.clock.install();
  const { errors } = await setup(page, { subject: true });
  await page.goto("/collaboration?channel=thread-two");
  const data = await stateAfterLoad(page);
  data.tasks[0] = { ...data.tasks[0], status: "FAILED", revision: 3 };
  data.tasks[1] = { ...data.tasks[1], status: "COMPLETED", revision: 3 };
  addRequest(data, "release", "Approve release?");
  addRequest(data, "publish", "Approve publishing?");
  await page.route("**/api/threads/thread-one", (route) =>
    route.fulfill({
      json: {
        thread: data.threads[0],
        tasks: data.tasks.filter((task) => task.thread_id === "thread-one"),
        runs: data.runs.filter((run) => run.thread_id === "thread-one"),
        conversations: [],
        artifacts: [],
        events: [],
      },
    }),
  );
  await nextToast(page);
  await expect(page.locator(".intent-toast-open")).toContainText("4 updates");
  await page.locator(".intent-toast-open").click();
  const center = page.locator(".intent-notifications");
  await expect(center).toBeVisible();
  await expect(center.locator(".intent-notification-row")).toHaveCount(5);
  await center
    .getByRole("button", { name: /Task failed Collect evidence/ })
    .click();
  await expect(page).toHaveURL(/channel=thread-one/);
  await expect(page.getByRole("dialog")).toHaveCount(1);
  await expect(
    page.getByRole("dialog").getByRole("heading", { name: "Collect evidence" }),
  ).toBeVisible();
  await expect(page.getByRole("dialog")).toContainText("Failed");
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Close", exact: true })
    .click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await page
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  await center.getByRole("button", { name: /Approve publishing\?/ }).click();
  await expect(page).toHaveURL(/channel=thread-two/);
  await expect(page.getByRole("dialog")).toHaveCount(1);
  await expect(page.getByRole("dialog")).toContainText("Approve publishing?");
  expect(errors).toEqual([]);
});

test("toasts are rate limited, deduplicated and cleared with queued updates on an authority switch", async ({
  page,
}) => {
  await page.clock.install();
  const { errors } = await setup(page);
  await page.route("**/auth/session", (route) =>
    route.fulfill({
      json: {
        id: "fixture-browser-session",
        deployment_administrator: true,
        mappings: [
          { id: "fixture-mapping", tenant: "acme", subject: "alice" },
          { id: "alice", tenant: "acme", subject: "alice" },
        ],
      },
    }),
  );
  await page.goto("/collaboration?channel=thread-one");
  const data = await stateAfterLoad(page);
  addRequest(data, "first", "First approval");
  await nextToast(page);
  await page
    .getByRole("button", { name: "Dismiss notification", exact: true })
    .click();
  await page.clock.runFor(500);
  await expect(page.locator(".intent-toast")).toHaveCount(0);
  addRequest(data, "second", "Second approval");
  await refreshState(page);
  await page.clock.runFor(15_000);
  await expect(page.locator(".intent-toast")).toHaveCount(0);
  // The held toast shows once the interval passes, then closes after 8 s, so
  // step the clock until it appears instead of jumping past it.
  for (let step = 0; step < 40; step++) {
    if (await page.locator(".intent-toast-open").count()) break;
    await page.clock.runFor(500);
  }
  await expect(page.locator(".intent-toast-open")).toContainText(
    "Second approval",
  );
  addRequest(data, "queued", "Queued approval");
  await refreshState(page);
  await page.clock.runFor(5500);
  await page.getByLabel("Account settings", { exact: true }).click();
  await page
    .getByRole("combobox", {
      name: "Choose the authority for this tab",
      exact: true,
    })
    .selectOption("mapping:acme:alice");
  await expect(
    page.getByRole("textbox", { name: "Message", exact: true }),
  ).toBeVisible();
  await page.clock.runFor(60_000);
  await expect(page.locator(".intent-toast")).toHaveCount(0);
  await page
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  await expect(page.locator(".intent-notifications")).toContainText(
    "Queued approval",
  );
  expect(errors).toEqual([]);
});

test("recent updates and throttled requests survive a temporary state outage", async ({
  page,
}) => {
  await page.clock.install();
  const { errors } = await setup(page, { subject: true });
  await page.goto("/collaboration?channel=thread-one");
  const data = await stateAfterLoad(page);
  let unavailable = false;
  await page.route("**/api/state**", (route) =>
    unavailable
      ? route.fulfill({
          status: 503,
          json: { error: "temporary state outage" },
        })
      : route.fulfill({ json: data }),
  );
  addRequest(data, "first", "First approval");
  await nextToast(page);
  const announcedAt = await page.evaluate(() => Date.now());
  await page
    .getByRole("button", { name: "Dismiss notification", exact: true })
    .click();
  data.tasks[0] = { ...data.tasks[0], status: "COMPLETED", revision: 3 };
  addRequest(data, "queued", "Approval queued before the outage");
  await refreshState(page);
  await page.clock.runFor(5500);
  await expect(page.locator(".intent-toast")).toHaveCount(0);
  unavailable = true;
  await refreshState(page);
  await page.clock.runFor(8000);
  await expect(page.getByRole("alert")).toContainText("temporary state outage");
  unavailable = false;
  await refreshState(page);
  await page.clock.runFor(5500);
  await expect(
    page.getByRole("textbox", { name: "Message", exact: true }),
  ).toBeVisible();
  const now = await page.evaluate(() => Date.now());
  await page.clock.runFor(
    Math.max(0, announcedAt + NOTICE_INTERVAL - now) + 500,
  );
  await expect(page.locator(".intent-toast-open")).toContainText("2 updates");
  await page.locator(".intent-toast-open").click();
  const center = page.locator(".intent-notifications");
  await expect(
    center.getByRole("button", { name: /Task completed Collect evidence/ }),
  ).toBeVisible();
  await expect(
    center.getByRole("button", { name: /Approval queued before the outage/ }),
  ).toBeVisible();
  expect(errors).toEqual([]);
});

test("app notifications appear in the bell, mark read on click, and follow relative links", async ({
  page,
}) => {
  const { errors } = await setup(page, { subject: true, locale: "en-US" });
  const markedRead: string[] = [];
  await page.route("**/api/app", async (route) => {
    const body = route.request().postDataJSON() as {
      query: string;
      variables?: { id?: string };
    };
    if (body.query.includes("markNotificationRead")) {
      if (body.variables?.id) markedRead.push(body.variables.id);
      return route.fulfill({ json: { data: { markNotificationRead: true } } });
    }
    return route.fulfill({
      json: {
        data: {
          myNotifications: [
            {
              id: "app-note-1",
              node: null,
              title: "Reports App",
              body: "KGI pace dropped below target.",
              link: "/collaboration?channel=thread-two",
              sourceKind: "viewer_token",
              createdAt: new Date().toISOString(),
              readAt: null,
            },
          ],
        },
      },
    });
  });
  await page.goto("/collaboration?channel=thread-one");
  await expect(
    page.getByRole("textbox", { name: "Message", exact: true }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  const center = page.locator(".intent-notifications");
  const row = center.getByRole("button", {
    name: /App notice.*KGI pace dropped below target.*Reports App/,
  });
  await expect(row).toBeVisible();
  await row.click();
  await expect.poll(() => markedRead).toEqual(["app-note-1"]);
  await expect(page).toHaveURL(/\/collaboration\?channel=thread-two/);
  expect(errors).toEqual([]);
});

test("app notifications stay empty when another user has none", async ({
  page,
}) => {
  const { errors } = await setup(page, { subject: true, locale: "en-US" });
  await page.route("**/api/app", (route) =>
    route.fulfill({ json: { data: { myNotifications: [] } } }),
  );
  await page.goto("/collaboration?channel=thread-one");
  await expect(
    page.getByRole("textbox", { name: "Message", exact: true }),
  ).toBeVisible();
  await page
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  const center = page.locator(".intent-notifications");
  await expect(center.getByText(/KGI pace dropped/)).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("App notice snapshots survive HTTP and GraphQL errors and reconcile reads from a second tab", async ({
  page,
  context,
}) => {
  let readAt: string | null = null;
  const notice = {
    id: "shared",
    node: null,
    title: "Reports",
    body: "Shared update",
    link: null,
    sourceKind: "viewer_token",
    createdAt: "2026-12-19T00:00:00Z",
  };
  const second = await context.newPage();
  let failure: "http" | "graphql" | "denied" | undefined;
  let polls = 0;
  for (const tab of [page, second]) {
    await tab.clock.install();
    await setup(tab, { subject: true, withoutWork: true });
    await tab.route("**/api/app", (route) => {
      if (route.request().postData()?.includes("markNotificationRead")) {
        readAt = new Date().toISOString();
        return route.fulfill({
          json: { data: { markNotificationRead: true } },
        });
      }
      if (tab === page) polls++;
      if (failure === "http")
        return route.fulfill({ status: 503, json: { error: "unavailable" } });
      if (failure === "denied")
        return route.fulfill({
          json: {
            errors: [
              { message: "Access denied", extensions: { code: "FORBIDDEN" } },
            ],
            data: null,
          },
        });
      if (failure === "graphql")
        return route.fulfill({
          json: {
            errors: [{ message: "unavailable" }],
            data: { myNotifications: [] },
          },
        });
      return route.fulfill({
        json: { data: { myNotifications: [{ ...notice, readAt }] } },
      });
    });
    await tab.goto("/collaboration?channel=thread-one");
    await expect(
      tab
        .getByRole("button", { name: "Notifications", exact: true })
        .locator(".bg-brand-mark"),
    ).toBeVisible();
  }
  const bell = page.getByRole("button", { name: "Notifications", exact: true });
  const dot = bell.locator(".bg-brand-mark");
  async function nextPoll() {
    const previous = polls;
    await page.clock.fastForward(31_000);
    await expect.poll(() => polls).toBeGreaterThan(previous);
    await page.clock.runFor(500);
  }
  for (const outage of ["http", "graphql"] as const) {
    failure = outage;
    await nextPoll();
    await expect(dot).toBeVisible();
  }
  failure = undefined;
  await nextPoll();
  await page.clock.runFor(2500);
  await expect(page.locator(".intent-toast")).toHaveCount(0);
  await second
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  await second
    .getByRole("button", { name: /App notice.*Shared update/ })
    .click();
  await expect.poll(() => readAt).not.toBeNull();
  await nextPoll();
  await expect(dot).toBeHidden();
  await bell.click();
  await expect(
    page.getByRole("button", { name: /App notice.*Shared update/ }),
  ).toBeVisible();
  for (const outage of ["denied", "http"] as const) {
    failure = outage;
    await nextPoll();
    await expect(
      page.getByRole("button", { name: /App notice.*Shared update/ }),
    ).toHaveCount(0);
  }
});

test("reading App notices does not acknowledge a different subject's notices in the same Tenant", async ({
  page,
  context,
}) => {
  for (const subjectName of ["alice", "bob"]) {
    const tab = subjectName === "alice" ? page : await context.newPage();
    await setup(tab, { subject: true, subjectName, withoutWork: true });
    await tab.route("**/api/app", (route) =>
      route.fulfill({
        json: {
          data: {
            myNotifications: [
              {
                id: subjectName,
                node: null,
                title: "Reports",
                body: "Notice for " + subjectName,
                link: null,
                sourceKind: "viewer_token",
                createdAt: "2026-12-19T00:00:00Z",
                readAt: null,
              },
            ],
          },
        },
      }),
    );
    await tab.goto("/collaboration?channel=thread-one");
    const bell = tab.getByRole("button", {
      name: "Notifications",
      exact: true,
    });
    await expect(bell.locator(".bg-brand-mark")).toBeVisible();
    await bell.click();
    await expect(tab.locator(".intent-notifications")).toContainText(
      "Notice for " + subjectName,
    );
  }
});

test("an App API Duty decision link opens the named takeover", async ({
  page,
}) => {
  await setup(page, { subject: true, tenantActions: ["duty.administer"] });
  const duty = {
    id: "weekly-review",
    title: "Weekly review",
    mission: "Review all updates",
    agent: { id: "reporter", version: "1.0.0" },
    trigger: null,
    next_scheduled_at: null,
    status: "stopped",
    halt: "requester_left",
    requester: "alice",
    thread_deleted: true,
    may_take_over: true,
  };
  await page.route("**/api/duties?scope=tenant", (route) =>
    route.fulfill({ json: [duty] }),
  );
  await page.route("**/api/duties/weekly-review", (route) =>
    route.fulfill({ json: { duty, ticks: [] } }),
  );
  await page.goto("/settings?view=schedules&duty=weekly-review");
  await expect(page.getByText("Review all updates")).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Take over and resume" }),
  ).toBeVisible();
});
