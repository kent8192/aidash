import { readFile } from "node:fs/promises";
import {
  expect,
  test,
  type FrameLocator,
  type Page,
  type Route,
} from "@playwright/test";
import { REPORT_SECTION_ORDER } from "../../apps/builtin/reports/domain/logic.ts";
import { routeReport } from "../../apps/builtin/reports/tools/route_report.ts";
import { createHandler } from "../../apps/builtin/reports/server.ts";
import {
  createFakeTenant,
  type FakeAppApi,
  type FakeCaller,
  MEASURE_TOOL,
  PLACEMENT_ID,
  viaReports,
} from "../../apps/builtin/reports/tests/support/fake_app_api.ts";
import {
  addDuty,
  addKgi,
  addKpi,
  addMeasurement,
  addTask,
  appApi,
  approveAll,
  startRun,
} from "../../apps/builtin/reports/tests/support/harness.ts";
import { bridgeScript } from "./app-bridge.ts";
import { installBearerDashboard } from "./auth-fixture";
import { defaultNode, emptyOrgChart, tenantSubject } from "./registry-fixture";

/**
 * The built-in Reports app inside the dashboard (#1868, V1-V5).
 *
 * The iframe runs what ships: the handler, the static files, the Report Router,
 * the gateway's bridge and htmx from the CDN the page names. Only Aidash itself is replaced, by an
 * App API that keeps versioned Records and parses the app's real queries
 * (`apps/builtin/reports/tests/support/fake_app_api.ts`).
 */

const REPORTS_ORIGIN = `https://${PLACEMENT_ID}.aidashusercontent.app`;
const STATIC_DIR = new URL(
  "../../apps/builtin/reports/static/",
  import.meta.url,
);
const STATIC_FILES: Record<string, [file: string, type: string]> = {
  "/": ["index.html", "text/html"],
  "/_aidash/ticket": ["index.html", "text/html"],
  "/styles.css": ["styles.css", "text/css"],
};
const SANDBOX_VALUE =
  "allow-scripts allow-same-origin allow-forms allow-popups allow-downloads";

const script = (subject: string): FakeCaller => ({
  subject,
  scriptToolVersion: MEASURE_TOOL,
});
const model = (subject: string): FakeCaller => ({ subject, runId: "run-llm" });

function nodesFor(api: FakeAppApi, subject: string) {
  const member = api.members.find((m) => m.subject === subject);
  return api.nodes
    .filter((n) => member?.isTenantAdministrator || member?.nodeRoles[n.name])
    .map((n) => ({
      ...defaultNode,
      name: n.name,
      label: n.name,
      default: n.isDefault,
      address: `aidash://node/${n.name}`,
    }));
}

function placement() {
  return {
    id: PLACEMENT_ID,
    app_id: "aidash.reports",
    app_name: { en: "Reports", ja: "レポート" },
    source: "builtin",
    scope: "tenant",
    node: null,
    allowed_nodes: [],
    name: "Reports",
    origin: REPORTS_ORIGIN,
    settings: {},
    viewer_restriction: null,
    pinned: true,
    serving_version: "1.0.0",
    pod_status: "running",
    last_opened_at: "2026-12-16T12:00:00Z",
    updated_at: "2026-12-16T12:00:00Z",
    revision: 1,
  };
}

/** The Node's Kanban, from the same Tasks and decisions the App API serves. */
function kanban(api: FakeAppApi, node: string) {
  const column = (name: string) => ({
    cards: api.tasks
      .filter((t) => t.node === node && t.kanbanColumn === name)
      .map((t) => ({
        thread_id: t.threadId,
        number: t.cardNumber ?? 0,
        title: t.threadTitle,
        column: name,
        ending: null,
        conducted: false,
        from_another_node: false,
        participant_count: 1,
        why: null,
        requester: "Alice",
        open_questions: 0,
        open_approvals: api.decisions.filter(
          (d) => d.cardThreadId === t.threadId,
        ).length,
        playbooks: null,
        tasks_by_status: { [t.status]: 1 },
        last_changed_at: api.now.toISOString(),
        closed_at: null,
      })),
    next_cursor: null,
  });
  return {
    duty_stacks: {},
    planning: column("planning"),
    your_turn: column("your_turn"),
    doing: column("doing"),
    stuck: column("stuck"),
    ended: column("ended"),
  };
}

/** Signs `subject` in to a dashboard whose Reports Placement reads `api`. */
async function openDashboard(page: Page, api: FakeAppApi, subject: string) {
  await page.unrouteAll({ behavior: "ignoreErrors" });
  await installBearerDashboard(page, "fixture", {
    tenant: "acme",
    name: subject,
  });
  await page.addInitScript(() => {
    localStorage.setItem("aidash-locale", "en-US");
  });

  const handler = createHandler({
    apiUrl: "http://api.test/",
    fetch: api.fetch,
    now: () => new Date(api.now),
  });
  await page.route(`${REPORTS_ORIGIN}/**`, async (route) => {
    const request = route.request();
    const { pathname } = new URL(request.url());
    const file = STATIC_FILES[pathname];
    if (file) {
      return route.fulfill({
        contentType: file[1],
        body: await readFile(new URL(file[0], STATIC_DIR), "utf8"),
      });
    }
    if (pathname.startsWith("/_aidash/")) {
      // The Gateway's own files, and an event stream that has nothing to say.
      return pathname === "/_aidash/events"
        ? route.fulfill({ status: 204 })
        : route.fulfill({
            contentType: pathname.endsWith(".css")
              ? "text/css"
              : "text/javascript",
            body: pathname.endsWith("bridge.js")
              ? await bridgeScript(new URL(page.url()).origin)
              : "",
          });
    }
    const response = await handler(
      new Request(request.url(), {
        method: request.method(),
        headers: {
          "content-type":
            request.headers()["content-type"] ??
            "application/x-www-form-urlencoded",
          "x-aidash-viewer-token": `viewer-${subject}`,
          ...Object.fromEntries(
            ["hx-target", "accept-language"].flatMap((name) => {
              const value = request.headers()[name];
              return value ? [[name, value]] : [];
            }),
          ),
        },
        body: request.method() === "POST" ? (request.postData() ?? "") : null,
      }),
    );
    return route.fulfill({
      status: response.status,
      headers: Object.fromEntries(response.headers),
      body: await response.text(),
    });
  });

  const access = { ...tenantSubject, subject };
  const nodes = nodesFor(api, subject);
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const { pathname } = new URL(request.url());
    if (pathname === "/api/events/stream") return route.abort();
    if (pathname === "/api/session") {
      return route.fulfill({ json: { access, node_id: nodes[0].address } });
    }
    if (pathname === "/api/tenants/acme/nodes") {
      return route.fulfill({ json: nodes });
    }
    if (pathname === "/api/state") {
      return route.fulfill({
        json: {
          access,
          node: { id: nodes[0].address },
          deployment: {
            id: nodes[0].address,
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    }
    if (pathname.endsWith("/org-chart")) {
      return route.fulfill({ json: emptyOrgChart });
    }
    if (pathname === "/api/duties/notices") {
      return route.fulfill({ json: { stopped: [], scheduled_tasks: [] } });
    }
    const board = /^\/api\/nodes\/([^/]+)\/kanban$/.exec(pathname);
    if (board) {
      return route.fulfill({ json: kanban(api, decodeURIComponent(board[1])) });
    }
    if (pathname === "/api/app") {
      // The bell reads what the Router's `notify` left for this person.
      return route.fulfill({
        json: {
          data: {
            myNotifications: api.notices
              .filter((n) => n.subject === subject)
              .map((n, i) => ({
                id: `notice-${i}`,
                node: null,
                title: n.title,
                body: n.body,
                link: n.link,
                sourceKind: "command_credential",
                createdAt: api.now.toISOString(),
                readAt: null,
              })),
          },
        },
      });
    }
    if (pathname === "/api/app-placements") {
      return route.fulfill({ json: [placement()] });
    }
    if (pathname === "/api/app-placements/warm") {
      return route.fulfill({ status: 204 });
    }
    if (pathname === `/api/app-placements/${PLACEMENT_ID}/ticket`) {
      return route.fulfill({
        json: {
          url: `${REPORTS_ORIGIN}/_aidash/ticket?t=one-time`,
          origin: REPORTS_ORIGIN,
          expires_at: "2099-01-01T00:00:00Z",
          pod_status: "running",
        },
      });
    }
    return route.fulfill({ json: [] });
  });
}

/** Opens the Reports Placement on `node` and waits for the first Report. */
async function openReports(page: Page, node: string) {
  await page.goto(`/nodes/${node}/apps/${PLACEMENT_ID}`);
  const frame = page.frameLocator('iframe[title="Reports"]');
  await expect(
    frame.getByRole("heading", { name: "Reports", exact: true }),
  ).toBeVisible();
  return frame;
}

/**
 * Waits until the form in the drawer has taken the keyboard, a moment after it is
 * there: what is typed before that lands in two fields.
 */
async function drawerReady(frame: FrameLocator) {
  await expect(frame.locator("#drawer [autofocus]")).toBeFocused();
}

/** Picks an entry of the page's Manage menu. */
async function manage(frame: FrameLocator, entry: string) {
  const header = frame.locator(".rp-header");
  await header.locator("[popovertarget]").click();
  await header.getByRole("button", { name: entry, exact: true }).click();
  await drawerReady(frame);
}

/** Every message an app asked the dashboard to open something with. */
async function recordOpenMessages(page: Page) {
  const messages: Array<Record<string, unknown>> = [];
  await page.exposeFunction(
    "recordOpenMessage",
    (payload: Record<string, unknown>) => {
      messages.push(payload);
    },
  );
  await page.addInitScript(() => {
    if (window !== window.top) return;
    window.addEventListener("message", (event) => {
      if (event.data?.type !== "aidash:open") return;
      void (
        window as unknown as {
          recordOpenMessage: (p: unknown) => Promise<void>;
        }
      ).recordOpenMessage(event.data);
    });
  });
  return messages;
}

const onlyId = (api: FakeAppApi, node: string, kind: string, name: string) => {
  const found = api.live(node, kind).filter((r) => r.name === name);
  expect(found).toHaveLength(1);
  return found[0].id;
};

test("V1: administrators set KGIs and see measurements, pace and failures in their own time zone", async ({
  page,
}) => {
  const api = createFakeTenant();
  await openDashboard(page, api, "alice");
  const frame = await openReports(page, "default");
  const iframe = page.locator('iframe[title="Reports"]');
  await expect(iframe).toHaveAttribute("sandbox", SANDBOX_VALUE);
  const content = frame.locator("#app-content");
  await expect(content).toContainText("Built without a model");
  await expect(content).toContainText("Times are shown in Asia/Tokyo.");

  const sections = frame.locator("[data-section-id]");
  expect(
    await sections.evaluateAll((els) =>
      els.map((el) => el.getAttribute("data-section-id")),
    ),
  ).toEqual([...REPORT_SECTION_ORDER]);
  await expect(
    frame.locator('details[data-section-id="uncertified_kpis"]'),
  ).not.toHaveAttribute("open");

  await manage(frame, "New KGI");
  const dialog = frame.getByRole("dialog", { name: "New KGI" });
  await dialog.locator('select[name="scope"]').selectOption("tenant");
  await dialog.locator('input[name="name"]').fill("Shipped PRs");
  await dialog.locator('input[name="unit"]').fill("prs");
  await dialog.locator('input[name="target"]').fill("100");
  await dialog.getByRole("button", { name: "Create KGI" }).click();
  await expect(dialog).toHaveCount(0);
  const kgi = onlyId(api, "default", "kgi", "Shipped PRs");
  const card = frame.locator(`#kgi-${kgi}`);
  await expect(card).toContainText("Tenant KGI");

  // Half of December has passed in Tokyo, so 51 of 100 is expected by now.
  // Written now: a tool's value counts only once the KGI has named the tool.
  const written = api.now.toISOString();
  addMeasurement(api, "default", kgi, 40, script("alice"), written, {
    measuredAt: "2026-12-10T03:00:00.000Z",
  });
  addMeasurement(api, "default", kgi, null, script("alice"), written, {
    measuredAt: "2026-12-16T03:00:00.000Z",
    status: "failed",
    error: "upstream timeout",
  });
  await openReports(page, "default");
  await expect(card).toContainText("40 prs");
  await expect(card).toContainText("Behind pace 22%");
  await expect(card).toContainText("upstream timeout");
  await expect(card).toContainText("Last good: 40");
  // 03:00 UTC is noon in Tokyo.
  await expect(card).toContainText("12:00");

  await manage(frame, "Enter a value by hand");
  const manual = frame.getByRole("dialog", {
    name: "Enter a value by hand",
  });
  await manual.locator('input[name="value"]').fill("15");
  await manual.getByRole("button", { name: "Write measurement" }).click();
  await expect(card).toContainText("55 prs");
  await expect(card).toContainText("On course");

  // A Node Administrator sets KGIs on their own Node, and no Tenant KGI.
  await openDashboard(page, api, "bob");
  await openReports(page, "eng");
  await manage(frame, "New KGI");
  await expect(
    dialog.locator('select[name="scope"] option[value="tenant"]'),
  ).toHaveCount(0);
  await expect(dialog.locator('select[name="node"] option')).toHaveText([
    "eng",
  ]);
  await dialog.locator('input[name="name"]').fill("Eng Throughput");
  await dialog.locator('input[name="target"]').fill("50");
  await dialog.getByRole("button", { name: "Create KGI" }).click();
  await expect(frame.locator('section[data-section-id="kgis"]')).toContainText(
    "Eng Throughput",
  );
  onlyId(api, "eng", "kgi", "Eng Throughput");
});

test("V2: a Certification survives a new target and lapses for good with the KPI's meaning", async ({
  page,
}) => {
  const api = createFakeTenant();
  const kgi = addKgi(api, "eng");
  addDuty(api, "d-review", "eng", "dave");
  const kpi = addKpi(
    api,
    "eng",
    { kgiId: kgi, dutyId: "d-review", name: "Review Velocity", target: 20 },
    model("dave"),
  );
  await openDashboard(page, api, "bob");
  const frame = await openReports(page, "eng");
  const uncertified = frame.locator('[data-section-id="uncertified_kpis"]');
  const certified = frame.locator('[data-section-id="certified_kpis"]');
  const edit = frame.getByRole("dialog", { name: "Edit KPI: Review Velocity" });
  const act = async (action: string) => {
    const card = frame.locator(`#kpi-${kpi}`);
    await card.locator("[popovertarget]").click();
    await card.getByRole("button", { name: action, exact: true }).click();
  };
  const save = async (name: string, value: string) => {
    await act("Edit");
    await drawerReady(frame);
    await edit.locator(`input[name="${name}"]`).fill(value);
    await edit.getByRole("button", { name: "Save KPI" }).click();
    await expect(edit).toHaveCount(0);
  };

  await uncertified.locator("> summary").click();
  await expect(uncertified).toContainText("uncertified (agent-proposed)");
  await act("Certify");
  await expect(certified).toContainText("certified");

  await save("target", "35");
  await expect(certified).toContainText("target 35");
  await expect(certified).toContainText("certified");

  await save("unit", "hours");
  await expect(uncertified).toContainText("certification lapsed");
  await expect(uncertified).toContainText("meaning changed (unit)");
  // The old unit again does not bring the old Certification back.
  await save("unit", "tasks");
  await expect(uncertified).toContainText("certification lapsed");

  await act("Certify");
  await expect(certified.locator(`#kpi-${kpi}`)).toContainText("certified");
});

test("V3: a follow's Report Duty is confirmed in the dashboard and rings only the bell, only on a change", async ({
  page,
}) => {
  const api = createFakeTenant();
  const kgi = addKgi(api, "default", { scope: "tenant", name: "Shipped PRs" });
  addMeasurement(api, "default", kgi, 40, script("alice"));
  const messages = await recordOpenMessages(page);
  await openDashboard(page, api, "alice");
  // Opened on another Node, the follow still belongs to the default Node.
  const frame = await openReports(page, "eng");
  await frame
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  const drawer = frame.getByRole("dialog", { name: "Notifications" });
  await drawerReady(frame);
  // A refused form stays open with what was typed, and says why.
  await drawer.locator('input[name="batch_minutes"]').fill("45");
  await drawer.locator('input[name="mode"][value="selected"]').check();
  await drawer.getByRole("button", { name: "Add follow" }).click();
  await expect(drawer.getByRole("alert")).toBeVisible();
  await expect(drawer.locator('input[name="batch_minutes"]')).toHaveValue("45");
  await drawer.locator('input[name="mode"][value="all_followed"]').check();
  await drawer.getByRole("button", { name: "Add follow" }).click();
  await expect(drawer).toHaveCount(0);
  const follow = onlyId(api, "default", "follow", "My Report");

  await frame
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  const draft = page.waitForRequest(
    (r) =>
      new URL(r.url()).pathname ===
      `/api/app-placements/${PLACEMENT_ID}/duty-drafts`,
  );
  await drawer.getByRole("button", { name: "Create Report Duty" }).click();
  await expect
    .poll(() => messages)
    .toEqual([
      {
        type: "aidash:open",
        target: "duty_template",
        id: "reports.follow",
        params: {
          node: "default",
          follow_id: follow,
          name: "My Report",
        },
      },
    ]);
  // The dashboard took the message: it asks Aidash for the Duty to confirm.
  expect((await draft).postDataJSON()).toEqual({
    template_id: "reports.follow",
    node: "default",
    params: { follow_id: follow, name: "My Report" },
  });

  addDuty(api, "d-report", "default", "alice", {
    triggers: [
      { id: "t-done", kind: "duty_completed", topic: null, everySeconds: null },
      {
        id: "t-topic",
        kind: "topic",
        topic: `reports.follow.${follow}`,
        everySeconds: null,
      },
    ],
  });
  approveAll(api);
  const fire = (id: string, kind: string, event: unknown) =>
    routeReport(
      { event, trigger: { id, kind }, open_tasks: [] },
      appApi(api, startRun(api, api.callers.get("router-alice")!)),
      new Date(api.now),
    );
  /** A Duty completes, and the interval it opens ends. */
  const gather = async () => {
    expect(await fire("t-done", "duty_completed", {})).toEqual({
      action: "act",
    });
    const sent = api.events[api.events.length - 1];
    api.now = new Date(sent.deliverAt ?? "");
    return () => fire("t-topic", "topic", sent.payload);
  };
  const bell = page.getByRole("button", { name: "Notifications", exact: true });
  expect(await (await gather())()).toEqual({ action: "drop" });
  await openReports(page, "default");
  await expect(bell.locator(".bg-brand-mark")).toHaveCount(0);

  addMeasurement(api, "default", kgi, 15, script("alice"));
  const deliver = await gather();
  expect(await deliver()).toEqual({ action: "act" });
  expect(await deliver()).toEqual({ action: "drop" });
  await openReports(page, "default");
  await expect(bell.locator(".bg-brand-mark")).toBeVisible();
  await bell.click();
  await expect(
    page
      .locator(".intent-notifications")
      .getByRole("button", { name: /App notice.*KGI Shipped PRs: 55 tasks/ }),
  ).toHaveCount(1);
  expect(api.notices.map((n) => n.link)).toEqual([
    `/nodes/default/apps/${PLACEMENT_ID}`,
  ]);
});

test("V4: each person sees their own Nodes, and a model's numbers never count for a KGI", async ({
  page,
}) => {
  const api = createFakeTenant();
  const tenantKgi = addKgi(api, "default", {
    scope: "tenant",
    name: "Tenant Output",
  });
  const engKgi = addKgi(api, "eng", { name: "Left behind" }, viaReports("bob"));
  addDuty(api, "d-intake", "default", "alice");
  addDuty(api, "d-private", "eng", "bob", { halt: "requester_left" });
  const kpi = addKpi(api, "default", {
    kgiId: tenantKgi,
    dutyId: "d-intake",
    name: "Intake",
  });
  addMeasurement(api, "default", tenantKgi, 30, script("alice"));
  addMeasurement(api, "default", tenantKgi, 15, viaReports("alice"));
  addMeasurement(api, "default", tenantKgi, 999, model("alice"));
  const laundered = addMeasurement(
    api,
    "default",
    tenantKgi,
    500,
    model("alice"),
  );
  api.update(laundered, { note: "checked" }, viaReports("alice"));
  addMeasurement(api, "default", kpi, 12, model("alice"));
  const bob = api.members.find((m) => m.subject === "bob");
  if (!bob) throw new Error("bob is missing");
  bob.nodeRoles = {};

  await openDashboard(page, api, "alice");
  const frame = await openReports(page, "default");
  const pending = frame.locator('[data-section-id="pending_decisions"]');
  await expect(frame.locator(`#kgi-${tenantKgi}`)).toContainText("45 tasks");
  await expect(frame.locator(`#kgi-${tenantKgi}`)).toContainText(
    "2 model values excluded",
  );
  await expect(frame.locator(`#kgi-${engKgi}`)).toBeVisible();
  await expect(pending).toContainText("Left behind");
  await frame.locator('[data-section-id="uncertified_kpis"] > summary').click();
  await expect(frame.locator(`#kpi-${kpi}`)).toContainText("12 tasks");
  await expect(frame.locator(`#kpi-${kpi}`)).toContainText("self-reported");

  await openDashboard(page, api, "carol");
  await openReports(page, "default");
  await expect(frame.locator(`#kgi-${tenantKgi}`)).toContainText("45 tasks");
  await expect(frame.locator(`#kgi-${engKgi}`)).toHaveCount(0);
  await expect(pending).not.toContainText("Left behind");
  await expect(frame.locator("#app-content")).not.toContainText(
    "Duty d-private",
  );
});

test("V5: pending decisions and stopped work are the Kanban's Cards, each with a way back", async ({
  page,
}) => {
  const api = createFakeTenant();
  const waiting = (number: number, threadTitle: string, kind: string) => {
    addTask(api, String(number), "default", {
      threadTitle,
      cardNumber: number,
      kanbanColumn: "your_turn",
      status: "WAITING_APPROVAL",
    });
    api.decisions.push({
      id: `decision-${number}`,
      kind,
      node: "default",
      cardThreadId: `card-${number}`,
      cardNumber: number,
      waitingSince: "2026-12-16T11:00:00Z",
      waitingSeconds: 3600,
      link: null,
    });
  };
  waiting(101, "Approve release", "approval");
  waiting(102, "Answer schema question", "question");
  addTask(api, "201", "default", {
    threadTitle: "Fix flaking runner",
    cardNumber: 201,
    kanbanColumn: "stuck",
  });
  addTask(api, "301", "default", {
    threadTitle: "Background indexing",
    cardNumber: 301,
  });
  const messages = await recordOpenMessages(page);
  await openDashboard(page, api, "alice");

  await page.goto("/kanban");
  const column = (name: string) =>
    page.getByRole("region", { name, exact: true });
  await expect(column("Your turn")).toContainText("T-101");
  await expect(column("Your turn")).toContainText("T-102");
  await expect(column("Stuck")).toContainText("T-201");

  const frame = await openReports(page, "default");
  const cardsIn = (section: string) =>
    frame
      .locator(`[data-section-id="${section}"] button[data-open-target="card"]`)
      .evaluateAll((els) =>
        els.map((el) => el.getAttribute("data-open-id") ?? "").sort(),
      );
  const board = kanban(api, "default");
  expect(await cardsIn("pending_decisions")).toEqual(
    board.your_turn.cards.map((c) => c.thread_id).sort(),
  );
  expect(await cardsIn("stopped_work")).toEqual(
    board.stuck.cards.map((c) => c.thread_id).sort(),
  );
  await expect(frame.locator("#app-content")).not.toContainText(
    "Background indexing",
  );

  await frame
    .locator('[data-section-id="stopped_work"] button[data-open-target="card"]')
    .click();
  await expect
    .poll(() => messages)
    .toEqual([
      {
        type: "aidash:open",
        target: "card",
        id: "card-201",
        params: { node: "default" },
      },
    ]);
  await expect(page).toHaveURL(/channel=card-201/);
});

test("V6: a stopped Duty opens in the dashboard's Duty settings", async ({
  page,
}) => {
  const api = createFakeTenant();
  addDuty(api, "d-billing", "eng", "alice", { halt: "failures" });
  await openDashboard(page, api, "alice");
  const frame = await openReports(page, "default");
  const stopped = frame.locator('[data-section-id="stopped_work"]');
  await expect(stopped).toContainText("Its time trigger kept failing.");
  await stopped.getByRole("button", { name: "Open Duty" }).click();
  await expect(page).toHaveURL(/\/settings\?.*duty=d-billing/);
});

test("the page keeps its menus, dialogs and folds without a script of its own", async ({
  page,
}) => {
  const api = createFakeTenant();
  addKgi(api, "default", { name: "Shipped PRs" });
  await openDashboard(page, api, "alice");
  const frame = await openReports(page, "default");
  const content = frame.locator("#app-content");
  const manageButton = frame.locator(".rp-header [popovertarget]");
  const entry = frame
    .locator(".rp-header")
    .getByRole("button", { name: "New KGI", exact: true });
  const dialog = frame.getByRole("dialog", { name: "New KGI" });

  // Escape closes the menu first, then the dialog, and the keyboard stays there.
  await manageButton.press("Enter");
  await expect(entry).toBeVisible();
  await manageButton.press("Escape");
  await expect(entry).toBeHidden();
  await expect(manageButton).toBeFocused();
  await manageButton.press("Enter");
  await entry.press("Enter");
  await expect(dialog).toBeVisible();
  await expect(entry).toBeHidden();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(manageButton).toBeFocused();

  // Only the Tenant's own throughput needs no Node to choose.
  await manage(frame, "New KGI");
  const node = dialog.locator('select[name="node"]');
  await dialog.locator('select[name="scope"]').selectOption("tenant");
  await expect(node).toBeHidden();
  await dialog.locator('select[name="scope"]').selectOption("node");
  await expect(node).toBeVisible();
  await page.keyboard.press("Escape");

  // What the viewer opened stays open when the page is built again.
  const uncertified = frame.locator('[data-section-id="uncertified_kpis"]');
  await uncertified.locator("> summary").click();
  await expect(uncertified).toHaveAttribute("open", "");
  await manage(frame, "Enter a value by hand");
  const manual = frame.getByRole("dialog", { name: "Enter a value by hand" });
  await manual.locator('input[name="value"]').fill("15");
  await manual.getByRole("button", { name: "Write measurement" }).click();
  await expect(content).toContainText("15 ");
  await expect(manual).toBeHidden();
  await expect(uncertified).toHaveAttribute("open", "");
  await expect(manageButton).toBeFocused();
});

test("a request Aidash never answers is said, and the page stays usable", async ({
  page,
}) => {
  const api = createFakeTenant();
  await openDashboard(page, api, "alice");
  const frame = await openReports(page, "default");
  await manage(frame, "New KGI");
  const dialog = frame.getByRole("dialog", { name: "New KGI" });
  await dialog.locator('input[name="name"]').fill("Shipped PRs");
  await dialog.locator('input[name="target"]').fill("5");

  const lost = `${REPORTS_ORIGIN}/**`;
  const abort = (route: Route) => route.abort();
  await page.route(lost, abort);
  await dialog.getByRole("button", { name: "Create KGI" }).click();
  await expect(dialog.getByRole("alert")).toContainText("did not go through");
  await expect(dialog.locator('input[name="name"]')).toHaveValue("Shipped PRs");
  await page.keyboard.press("Escape");
  await frame
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  await expect(frame.getByRole("alert")).toContainText("did not go through");
  await expect(frame.getByRole("dialog")).toHaveCount(0);

  await page.unroute(lost, abort);
  await frame
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  await expect(
    frame.getByRole("dialog", { name: "Notifications" }),
  ).toBeVisible();
  await expect(frame.getByRole("alert")).toHaveCount(0);
});

test("a narrow screen starts with the long lists folded and scrolls only down", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const api = createFakeTenant();
  addKgi(api, "default", { name: "Shipped PRs" });
  await openDashboard(page, api, "alice");
  const frame = await openReports(page, "default");
  await expect(frame.locator("#app-content")).toContainText("Shipped PRs");
  const folded = frame.locator('details[data-fold="narrow"]');
  expect(await folded.count()).toBeGreaterThan(0);
  expect(
    await folded.evaluateAll((all) =>
      all.every((one) => !(one as HTMLDetailsElement).open),
    ),
  ).toBe(true);
  expect(
    await frame
      .locator("html")
      .evaluate((html) => html.scrollWidth - html.clientWidth),
  ).toBeLessThanOrEqual(0);
});
