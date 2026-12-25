import { expect, test, type Page } from "@playwright/test";
import { readFileSync } from "node:fs";
import type { NodeRecord } from "../src/generated/models";
import { installBearerDashboard } from "./auth-fixture";
import { defaultThreadApprovalMode, emptyOrgChart } from "./registry-fixture";

const access = { kind: "subject", tenant: "alpha", subject: "alice" };
const deployment = "aidash://home";
const created = "2026-10-21T00:00:00Z";

const node = (name: string, label: string, isDefault = false): NodeRecord => ({
  name,
  address: `${deployment}/${name}`,
  label,
  default: isDefault,
  created_at: created,
  state: "live",
  deletion: null,
  storage_retained_until_purge: false,
  retained_storage_bytes: name === "first" ? 4096 : 0,
});
const deleted = (name: string, by = "tenant_administrator"): NodeRecord => ({
  ...node(name, name),
  state: "deleted",
  storage_retained_until_purge: true,
  deletion: {
    id: `deletion-${name}`,
    deleted_at: created,
    deleted_by_kind: by,
    purge_after: "2099-11-20T00:00:00Z",
    purged_at: null,
    purge_step: null,
    purge_failures: 0,
    purge_error: null,
    purge_failed_at: null,
  },
});
const thread = (id: string, title: string, owner: string) => ({
  id,
  node: owner,
  title,
  goal: `${title} goal`,
  state: {},
  revision: 1,
  created_at: created,
});
const registration = (
  owner: string,
  source: string,
  overrides: Record<string, unknown> = {},
) => ({
  node: owner,
  source_node: source,
  endpoint: null,
  key_id: null,
  atomic_transactions: false,
  enabled: true,
  revision: 1,
  actor: "oidc:identity",
  created_at: created,
  updated_at: created,
  // The Federation tool lists every registration record carries (ADR 0139).
  tool_request: { tools: ["task_create"], hosts: [] },
  tool_allowance: ["task_create"],
  tool_block: [],
  ...overrides,
});

/** One Tenant with two Nodes, a Thread in each, and a Tenant Administrator
 *  who may manage Nodes and their registrations. */
async function setup(
  page: Page,
  options: {
    lab?: { request?: boolean };
    member?: boolean;
    updateOnly?: boolean;
    toolAsks?: boolean;
    nodeAdmin?: boolean;
    administrator?: boolean;
    retained?: NodeRecord[];
    restoreConflict?: boolean;
    offering?: string | null;
    measurement?: number | null;
  } = {},
) {
  const nodes = [
    node("first", "Home", true),
    node("second", "Lab"),
    ...(options.retained ?? []),
  ];
  if (options.measurement !== undefined)
    nodes[1].retained_storage_bytes = options.measurement;
  const queries: URL[] = [];
  const actor = options.administrator
    ? { kind: "deployment_administrator" }
    : access;
  const registrations: Record<string, ReturnType<typeof registration>[]> = {
    first: [registration("first", `${deployment}/sibling`)],
    second: [],
  };
  const posts: { path: string; body: Record<string, unknown> }[] = [];
  let openedNode = "first";
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await installBearerDashboard(
    page,
    "fixture",
    options.administrator
      ? undefined
      : {
          tenant: "alpha",
          name: "alice",
        },
  );
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    const method = request.method();
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access: actor, node_id: deployment } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access: actor,
          offering:
            options.offering === undefined ? "self-hosted" : options.offering,
          deployment: {
            id: deployment,
            endpoint: "http://localhost",
            protocol_version: "0.4",
            key: null,
          },
          registry: [],
          threads: [
            thread("w-home", "Home research", "first"),
            thread("w-lab", "Lab notebook", "second"),
          ].filter(
            (row) =>
              !new URL(request.url()).searchParams.get("node") ||
              row.node === new URL(request.url()).searchParams.get("node"),
          ),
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
          human_requests:
            options.lab?.request &&
            (!new URL(request.url()).searchParams.get("node") ||
              new URL(request.url()).searchParams.get("node") === "second")
              ? [
                  {
                    id: "ask-lab",
                    thread_id: "w-lab",
                    run_id: "run-lab",
                    kind: "QUESTION",
                    prompt: "Which sample goes first?",
                    response: null,
                    answered_by: null,
                    created_at: created,
                  },
                ]
              : [],
        },
      });
    if (path === "/api/tenants/alpha/administration")
      return route.fulfill({
        json: {
          tenant: "alpha",
          label: null,
          actions: options.member
            ? []
            : options.updateOnly
              ? ["node.update"]
              : [
                  "node.delete",
                  "node.create",
                  "node.update",
                  "node_registration.read",
                  "node_registration.update",
                  ...(options.toolAsks ? ["node.federation_tools.manage"] : []),
                  ...(options.nodeAdmin ? ["node.administer"] : []),
                ],
          assignable_groups: [],
          policy_revision: 1,
        },
      });
    if (path === "/api/tenants/alpha/nodes") {
      if (method === "POST") {
        const body = request.postDataJSON();
        posts.push({ path, body });
        const added = node("third", body.label);
        nodes.push(added);
        registrations.third = [];
        return route.fulfill({ status: 201, json: added });
      }
      const url = new URL(request.url());
      queries.push(url);
      const rows =
        url.searchParams.get("include_deleted") === "true"
          ? nodes.slice(
              Number(url.searchParams.get("offset") ?? 0),
              Number(url.searchParams.get("offset") ?? 0) +
                Number(url.searchParams.get("limit")),
            )
          : nodes.filter((value) => value.state === "live");
      return route.fulfill({
        json:
          url.searchParams.get("include_deleted") === "true"
            ? rows
            : rows.map((value) => ({ ...value, retained_storage_bytes: null })),
      });
    }
    if (path === "/api/tenants")
      return route.fulfill({
        json: [
          {
            name: "alpha",
            label: "Alpha",
            personal: false,
            deletion: null,
            restorable: false,
            purgeable: false,
            purge: null,
          },
        ],
      });
    const lifecycle =
      /^\/api\/tenants\/alpha\/nodes\/([^/]+)\/(default|deletion|restore|purge)$/.exec(
        path,
      );
    if (lifecycle && method === "POST") {
      const target = nodes.find((value) => value.name === lifecycle[1])!;
      posts.push({
        path,
        body: request.postData() ? request.postDataJSON() : {},
      });
      if (lifecycle[2] === "restore" && options.restoreConflict)
        return route.fulfill({
          status: 409,
          json: { error: "Node capacity exceeded" },
        });
      if (lifecycle[2] === "default")
        nodes.forEach((value) => {
          value.default = value === target;
        });
      if (lifecycle[2] === "deletion")
        Object.assign(target, deleted(target.name), {
          label: target.label,
          retained_storage_bytes: target.retained_storage_bytes,
        });
      if (lifecycle[2] === "restore")
        Object.assign(target, {
          state: "live",
          deletion: null,
          storage_retained_until_purge: false,
        });
      if (lifecycle[2] === "purge") {
        target.state = "deleting";
        Object.assign(target.deletion!, {
          purge_step: "capability_objects",
          purge_failures: 3,
          purge_error: "storage unavailable",
          purge_failed_at: created,
        });
      }
      return route.fulfill({ json: target });
    }
    const relabel = /^\/api\/tenants\/alpha\/nodes\/([^/]+)$/.exec(path);
    if (relabel && method === "PATCH") {
      const body = request.postDataJSON();
      posts.push({ path, body });
      const target = nodes.find((value) => value.name === relabel[1])!;
      target.label = body.label;
      return route.fulfill({ json: target });
    }
    const registered =
      /^\/api\/tenants\/alpha\/nodes\/([^/]+)\/registrations$/.exec(path);
    if (registered) {
      const owner = registered[1];
      if (method === "POST") {
        const body = request.postDataJSON();
        posts.push({ path, body });
        const rows = registrations[owner];
        const index = rows.findIndex(
          (row) => row.source_node === body.source_node,
        );
        const next = registration(owner, body.source_node, {
          endpoint: body.endpoint ?? null,
          key_id: body.key_id ?? null,
          atomic_transactions: body.atomic_transactions,
          enabled: body.enabled,
          revision: body.expected_revision + 1,
        });
        if (index < 0) rows.push(next);
        else rows[index] = next;
        return route.fulfill({ json: next });
      }
      return route.fulfill({ json: registrations[owner] });
    }
    if (/\/registration-history$/.test(path))
      return route.fulfill({ json: [] });
    if (/^\/api\/threads\/[^/]+\/message-history$/.test(path))
      return route.fulfill({ json: { messages: [], next_before: null } });
    const snapshot = /^\/api\/threads\/([^/]+)$/.exec(path);
    if (snapshot && method === "GET")
      return route.fulfill({
        json: {
          thread: thread(
            snapshot[1],
            snapshot[1] === "w-lab" ? "Lab notebook" : "Home research",
            snapshot[1] === "w-lab"
              ? "second"
              : snapshot[1] === "w-new"
                ? openedNode
                : "first",
          ),
          tasks: [],
          artifacts: [],
          events: [],
          messages: [],
        },
      });
    if (path === "/api/threads" && method === "POST") {
      const body = request.postDataJSON();
      posts.push({ path, body });
      openedNode = body.target?.id ?? "first";
      return route.fulfill({
        json: thread("w-new", body.title, openedNode),
      });
    }
    // Every Thread composer shows the person's Approval Mode (#1008), and the
    // Thread dashboard shows the org chart (#1012).
    if (/^\/api\/threads\/[^/]+\/approval-mode$/.test(path))
      return route.fulfill({ json: defaultThreadApprovalMode });
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    // Each Node's settings show its Drive (#1019).
    if (/^\/api\/nodes\/[^/]+\/drive$/.test(path) && method === "GET")
      return route.fulfill({
        json: {
          drive: { closed: false, head: 0 },
          files: [],
          versions: [],
          trash: [],
          drive_bytes: 0,
          scratch_capacity_bytes: null,
          scratch_bytes: null,
          can_write: false,
          can_administer: false,
          next_after: null,
          index_confirmations: [],
        },
      });
    if (path === "/api/app" && method === "POST")
      return route.fulfill({ json: { data: { collections: [] } } });
    return route.fulfill({ json: [] });
  });
  return { posts, errors, registrations, queries };
}

const openAccountMenu = (page: Page) =>
  page.getByRole("button", { name: "Account settings", exact: true }).click();
const switcher = (page: Page) =>
  page.getByRole("button", { name: /^Switch request/ });

test("the selected Node decides which Threads are listed, and is remembered", async ({
  page,
}) => {
  const { errors } = await setup(page);
  const stateNodes: (string | null)[] = [];
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (url.pathname === "/api/state")
      stateNodes.push(url.searchParams.get("node"));
  });
  await page.goto("/");
  await switcher(page).click();
  const list = page.getByRole("navigation", { name: "Threads" });
  await expect(
    list.getByRole("link", { name: "# Home research" }),
  ).toBeVisible();
  await expect(list.getByRole("link", { name: "# Lab notebook" })).toHaveCount(
    0,
  );
  await page.keyboard.press("Escape");

  await openAccountMenu(page);
  const selector = page.getByTestId("node-selector");
  await expect(selector).toHaveValue("first");
  await selector.selectOption("second");
  await expect(page.getByText("home / Lab", { exact: true })).toBeVisible();
  await expect.poll(() => stateNodes).toContain("second");
  expect(stateNodes).toContain("first");

  await switcher(page).click();
  await expect(
    page
      .getByRole("navigation", { name: "Threads" })
      .getByRole("link", { name: "# Lab notebook" }),
  ).toBeVisible();
  await expect(
    page
      .getByRole("navigation", { name: "Threads" })
      .getByRole("link", { name: "# Home research" }),
  ).toHaveCount(0);

  await page.reload();
  await openAccountMenu(page);
  await expect(page.getByTestId("node-selector")).toHaveValue("second");
  expect(
    await page.evaluate(() => localStorage.getItem("aidash-node:alpha")),
  ).toBe("second");
  expect(errors).toEqual([]);
});

test("a link to a Thread of another Node opens in that Node", async ({
  page,
}) => {
  const { errors } = await setup(page);
  await page.goto("/collaboration?channel=w-lab");
  await expect(
    page.getByRole("heading", { name: "# Lab notebook", exact: true }),
  ).toBeVisible();
  await openAccountMenu(page);
  await expect(page.getByTestId("node-selector")).toHaveValue("second");
  expect(errors).toEqual([]);
});

test("a new Thread is created in the Node chosen in its form", async ({
  page,
}) => {
  const { posts, errors } = await setup(page);
  await page.goto("/");
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page
    .getByRole("button", { name: "Prepare a channel", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByLabel("Node", { exact: true })).toHaveValue("first");
  await dialog
    .getByRole("textbox", { name: "Title", exact: true })
    .fill("Draft");
  await dialog.getByLabel("Request", { exact: true }).fill("Work here");
  await dialog.getByLabel("Node", { exact: true }).selectOption("second");
  await dialog.getByRole("button", { name: "Create", exact: true }).click();
  await expect(page).toHaveURL(/channel=w-new/);
  expect(posts).toEqual([
    {
      path: "/api/threads",
      body: {
        title: "Draft",
        request: "Work here",
        target_kind: "node",
        target: { id: "second", version: "1" },
      },
    },
  ]);
  await openAccountMenu(page);
  await expect(page.getByTestId("node-selector")).toHaveValue("second");
  expect(errors).toEqual([]);
});

test("a saved video in the Node's Drive plays in its File preview", async ({
  page,
}) => {
  // Saved files live in the Node's Drive (#1019); the Thread Working Area
  // and its File preview pane are gone (#1176).
  const { errors } = await setup(page);
  const bytes = readFileSync(
    new URL("./fixtures/preview.mp4", import.meta.url),
  );
  const reads: (string | null)[] = [];
  await page.route(/\/api\/nodes\/first\/drive(\?.*)?$/, (route) =>
    route.fulfill({
      json: {
        drive: { closed: false, head: 3 },
        files: [
          {
            path: "saved.mp4",
            size: bytes.length,
            media_type: "video/mp4",
            added_in_version: 3,
          },
        ],
        versions: [],
        trash: [],
        drive_bytes: bytes.length,
        scratch_capacity_bytes: null,
        scratch_bytes: null,
        can_write: false,
        can_administer: false,
        next_after: null,
        index_confirmations: [],
      },
    }),
  );
  await page.route("**/api/nodes/first/drive/file?*", (route) => {
    const url = new URL(route.request().url());
    reads.push(
      `${url.searchParams.get("path")}@${url.searchParams.get("version")}`,
    );
    return route.fulfill({ body: bytes, contentType: "video/mp4" });
  });
  await page.goto("/settings?view=nodes");
  await page.getByRole("button", { name: "Preview", exact: true }).click();
  const preview = page.getByRole("dialog", { name: "saved.mp4" });
  const video = preview.locator("video");
  await expect(video).toBeVisible();
  await expect(video).toHaveAttribute("aria-label", "saved.mp4");
  await expect(video).toHaveJSProperty("controls", true);
  await expect
    .poll(() =>
      video.evaluate((element: HTMLVideoElement) => element.readyState),
    )
    .toBeGreaterThanOrEqual(1);
  expect(reads).toEqual(["saved.mp4@3"]);
  await page.keyboard.press("Escape");
  await expect(preview).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a Tenant Administrator adds and relabels Nodes", async ({ page }) => {
  const { posts, errors } = await setup(page);
  await page.goto("/settings?view=nodes");
  const rows = page.locator("[data-node]");
  await expect(rows).toHaveCount(2);
  await expect(rows.first()).toContainText("Home");
  await expect(rows.first()).toContainText("Default");
  await expect(rows.first()).toContainText(`${deployment}/first`);

  await page.getByRole("button", { name: "Add Node", exact: true }).click();
  await page.getByRole("dialog").getByLabel("Node label").fill("Staging");
  await page.getByRole("dialog").getByRole("button", { name: "Save" }).click();
  await expect(rows).toHaveCount(3);
  await expect(page.locator('[data-node="third"]')).toContainText("Staging");

  await page
    .locator('[data-node="second"]')
    .getByRole("button", { name: "Change label" })
    .click();
  await page.getByRole("dialog").getByLabel("Node label").fill("Laboratory");
  await page.getByRole("dialog").getByRole("button", { name: "Save" }).click();
  await expect(page.locator('[data-node="second"]')).toContainText(
    "Laboratory",
  );
  expect(posts).toEqual([
    { path: "/api/tenants/alpha/nodes", body: { label: "Staging" } },
    { path: "/api/tenants/alpha/nodes/second", body: { label: "Laboratory" } },
  ]);
  expect(errors).toEqual([]);
});

test("registering a Node of another Deployment pins its endpoint and key ID", async ({
  page,
}) => {
  const { posts, errors } = await setup(page);
  await page.goto("/settings?view=nodes");
  const registrations = page.locator("[data-registration]");
  await expect(registrations).toHaveCount(1);
  await expect(registrations).toContainText(`${deployment}/sibling`);

  await page.getByRole("button", { name: "Register a Node" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Node address").fill("aidash://away/other-node");
  await dialog.getByLabel("Endpoint").fill("https://aidash.example.com");
  await dialog.getByLabel("Key ID").fill("a".repeat(43));
  await dialog.getByRole("checkbox").check();
  await dialog.getByRole("button", { name: "Register", exact: true }).click();
  await expect(registrations).toHaveCount(2);
  const remote = page.locator('[data-registration="aidash://away/other-node"]');
  await expect(remote).toContainText("https://aidash.example.com");
  await expect(remote).toContainText("a".repeat(43));
  await expect(remote).toContainText("Atomic transactions");

  await remote.getByRole("button", { name: "Disable", exact: true }).click();
  await expect(remote).toContainText("Disabled");
  expect(posts.map((post) => post.body)).toEqual([
    {
      source_node: "aidash://away/other-node",
      atomic_transactions: true,
      enabled: true,
      expected_revision: 0,
      endpoint: "https://aidash.example.com",
      dashboard_origin: null,
      key_id: "a".repeat(43),
    },
    {
      source_node: "aidash://away/other-node",
      atomic_transactions: true,
      enabled: false,
      expected_revision: 1,
    },
  ]);
  expect(errors).toEqual([]);
});

test("a Node of this Deployment is registered with its address alone", async ({
  page,
}) => {
  const { posts, errors } = await setup(page);
  await page.goto("/settings?view=nodes");
  await page.getByRole("button", { name: "Register a Node" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("Node address").fill(`${deployment}/neighbour`);
  await expect(dialog.getByLabel("Endpoint")).toHaveCount(0);
  await expect(dialog.getByLabel("Key ID")).toHaveCount(0);
  await dialog.getByRole("button", { name: "Register", exact: true }).click();
  await expect(page.locator("[data-registration]")).toHaveCount(2);
  expect(posts.map((post) => post.body)).toEqual([
    {
      source_node: `${deployment}/neighbour`,
      atomic_transactions: false,
      enabled: true,
      expected_revision: 0,
    },
  ]);
  expect(errors).toEqual([]);
});

test("registrations belong to the selected Node", async ({ page }) => {
  const { errors } = await setup(page);
  await page.goto("/settings?view=nodes");
  await expect(page.locator("[data-registration]")).toHaveCount(1);
  await page
    .locator('[data-node="second"]')
    .getByRole("button", { name: "Work here" })
    .click();
  await expect(
    page.getByText("No Node is registered at this Node."),
  ).toBeVisible();
  await expect(page.locator("[data-registration]")).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("a question is listed and answered within its selected Node", async ({
  page,
}) => {
  const { errors } = await setup(page, { lab: { request: true } });
  await page.goto("/");
  await expect(page.getByRole("button", { name: /^Decisions/ })).toHaveCount(0);
  await openAccountMenu(page);
  await page.getByTestId("node-selector").selectOption("second");
  await page.getByRole("button", { name: /^Decisions/ }).click();
  const queue = page.getByRole("button", {
    name: /Lab \/ Lab notebook.*Which sample goes first\?/,
  });
  await expect(queue).toContainText("Lab / Lab notebook");
  await queue.click();
  const dialog = page.getByRole("dialog", { name: "Human input", exact: true });
  await expect(dialog.getByText("Which sample goes first?")).toBeVisible();
  await expect(page).toHaveURL(/channel=w-lab/);
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await expect(dialog).toBeHidden();
  await openAccountMenu(page);
  await expect(page.getByTestId("node-selector")).toHaveValue("second");
  expect(errors).toEqual([]);
});

/** The browser owns deliberate independent confirmation and stale-form handling;
 * actual record authority/CAS persistence is owned by HTTP/PostgreSQL tests. */
test("receiving keys require independent confirmation and discard stale consent", async ({
  page,
}) => {
  const { registrations, errors } = await setup(page);
  const source = "aidash://remote/remote-node";
  registrations.first.push(
    registration("first", source, {
      endpoint: "https://remote.example",
      key_id: "a".repeat(43),
      enabled: false,
    }),
  );
  const writes: Record<string, unknown>[] = [];
  let status = {
    key_id: "a".repeat(43),
    quarantined: false,
    keys_revision: 1,
    authorization_revision: 2,
    enabled: false,
  };
  let conflict = false;
  await page.route(
    "**/api/tenants/alpha/nodes/first/registration-keys**",
    async (route) => {
      if (route.request().method() === "GET")
        return route.fulfill({ json: status });
      const body = route.request().postDataJSON();
      writes.push(body);
      if (conflict) {
        conflict = false;
        status = { ...status, keys_revision: 3 };
        return route.fulfill({
          status: 409,
          json: { error: "revision changed" },
        });
      }
      status = {
        ...status,
        quarantined: body.action === "quarantine",
        keys_revision: status.keys_revision + 1,
      };
      return route.fulfill({ json: status });
    },
  );
  await page.goto("/settings?view=nodes");
  const row = page.locator(`[data-registration="${source}"]`);
  await row.getByRole("button", { name: "Manage key", exact: true }).click();
  await page
    .getByRole("button", { name: "Quarantine key", exact: true })
    .click();
  await expect(
    page.getByText("Key quarantined", { exact: true }),
  ).toBeVisible();
  await page
    .getByLabel("Independently confirmed key ID", { exact: true })
    .fill("b".repeat(43));
  await page
    .getByLabel("Public key PEM", { exact: true })
    .fill("-----BEGIN PUBLIC KEY-----\nfixture\n-----END PUBLIC KEY-----");
  const confirm = page.getByRole("button", {
    name: "Confirm key",
    exact: true,
  });
  await expect(confirm).toBeDisabled();
  await page
    .getByLabel("I checked the key ID through a separate trusted channel", {
      exact: true,
    })
    .check();
  conflict = true;
  await confirm.click();
  await expect(
    page.getByText(
      "The record changed. Review its current key and confirm again.",
      { exact: true },
    ),
  ).toBeVisible();
  await expect(confirm).toBeDisabled();
  await page
    .getByLabel("I checked the key ID through a separate trusted channel", {
      exact: true,
    })
    .check();
  await confirm.click();
  expect(writes).toEqual([
    {
      source_node: source,
      action: "quarantine",
      expected_keys_revision: 1,
      expected_authorization_revision: 2,
    },
    {
      source_node: source,
      action: "confirm",
      expected_keys_revision: 2,
      expected_authorization_revision: 2,
      expected_key_id: "b".repeat(43),
      public_key_pem:
        "-----BEGIN PUBLIC KEY-----\nfixture\n-----END PUBLIC KEY-----",
    },
    {
      source_node: source,
      action: "confirm",
      expected_keys_revision: 3,
      expected_authorization_revision: 2,
      expected_key_id: "b".repeat(43),
      public_key_pem:
        "-----BEGIN PUBLIC KEY-----\nfixture\n-----END PUBLIC KEY-----",
    },
  ]);
  // The successful POST also awaits list invalidation before the dialog can
  // close. Request capture alone does not establish that the form is idle.
  await expect(
    page.getByRole("button", { name: "Quarantine key", exact: true }),
  ).toBeEnabled();
  await page.getByRole("button", { name: "Close", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  // The receiver has no catalog/list entry. Prescribed HTTP snapshots exercise
  // routing and consent here; retained authority/persistence belongs to PG.
  const receiver = "quiet-harbor-ab12cd34";
  const retainedWrites: Record<string, unknown>[] = [];
  const retainedReads: string[] = [];
  const snapshots = [
    {
      key_id: "c".repeat(43),
      quarantined: true,
      keys_revision: 7,
      authorization_revision: 4,
      enabled: false,
    },
    {
      key_id: "d".repeat(43),
      quarantined: true,
      keys_revision: 9,
      authorization_revision: 4,
      enabled: false,
    },
  ];
  await page.route(
    `**/api/tenants/alpha/nodes/${receiver}/registration-keys**`,
    async (route) => {
      if (route.request().method() === "GET") {
        const selected = new URL(route.request().url()).searchParams.get(
          "source_node",
        );
        retainedReads.push(selected!);
        if (selected !== source)
          return route.fulfill({
            status: 404,
            json: { error: "registration not found" },
          });
        return route.fulfill({ json: snapshots.shift() });
      }
      retainedWrites.push(route.request().postDataJSON());
      if (retainedWrites.length === 1)
        return route.fulfill({
          status: 409,
          json: { error: "revision changed" },
        });
      if (retainedWrites.length === 2)
        return route.fulfill({
          json: {
            key_id: "e".repeat(43),
            quarantined: false,
            keys_revision: 10,
            authorization_revision: 4,
            enabled: false,
          },
        });
      return route.fulfill({
        status: 403,
        json: { error: "current authority revoked" },
      });
    },
  );
  const known = page.locator("section.panel").filter({
    has: page.getByRole("heading", {
      name: "Known registration key",
      exact: true,
    }),
  });
  await known.getByLabel("Receiving Node name", { exact: true }).fill(receiver);
  await known
    .getByLabel("Original source Node address", { exact: true })
    .fill(source);
  await known.getByRole("button", { name: "Look up key", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Manage key", exact: true });
  await expect(dialog.getByText("c".repeat(43), { exact: true })).toBeVisible();
  await expect(dialog).toContainText("This record is disabled.");
  const retainedConfirm = dialog.getByRole("button", {
    name: "Confirm key",
    exact: true,
  });
  const acknowledgement = dialog.getByLabel(
    "I checked the key ID through a separate trusted channel",
    { exact: true },
  );
  await dialog
    .getByLabel("Independently confirmed key ID", { exact: true })
    .fill("e".repeat(43));
  await dialog
    .getByLabel("Public key PEM", { exact: true })
    .fill("independently obtained public PEM");
  await expect(retainedConfirm).toBeDisabled();
  await acknowledgement.check();
  await retainedConfirm.click();
  await expect(dialog.getByText("d".repeat(43), { exact: true })).toBeVisible();
  await expect(retainedConfirm).toBeDisabled();
  expect(retainedWrites).toHaveLength(1); // a fresh GET, never an automatic POST retry
  expect(retainedReads).toEqual([source, source]);
  await acknowledgement.check();
  await retainedConfirm.click();
  await expect(dialog.getByText("e".repeat(43), { exact: true })).toBeVisible();
  expect(retainedWrites.slice(0, 2)).toEqual([
    {
      source_node: source,
      action: "confirm",
      expected_keys_revision: 7,
      expected_authorization_revision: 4,
      expected_key_id: "e".repeat(43),
      public_key_pem: "independently obtained public PEM",
    },
    {
      source_node: source,
      action: "confirm",
      expected_keys_revision: 9,
      expected_authorization_revision: 4,
      expected_key_id: "e".repeat(43),
      public_key_pem: "independently obtained public PEM",
    },
  ]);
  await dialog
    .getByRole("button", { name: "Quarantine key", exact: true })
    .click();
  await expect(dialog).toContainText(
    "Your current permissions do not allow this operation.",
  );
  await expect(
    dialog.getByRole("button", { name: "Confirm key", exact: true }),
  ).toHaveCount(0);
  await expect(dialog.getByText("e".repeat(43), { exact: true })).toHaveCount(
    0,
  );
  expect(retainedWrites).toHaveLength(3);
  expect(retainedWrites[2]).toEqual({
    source_node: source,
    action: "quarantine",
    expected_keys_revision: 10,
    expected_authorization_revision: 4,
  });
  await page.keyboard.press("Escape");
  await known
    .getByLabel("Original source Node address", { exact: true })
    .fill("aidash://unknown/wrong-source");
  await expect(
    known.getByRole("button", { name: "Manage key", exact: true }),
  ).toHaveCount(0);
  await known.getByRole("button", { name: "Look up key", exact: true }).click();
  await expect(known).toContainText("registration not found");
  await expect(dialog).toHaveCount(0);
  expect(retainedWrites).toHaveLength(3);
  await expect(page.locator(`[data-node="${receiver}"]`)).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("Node management switches the default, confirms deletion and falls back to the live default", async ({
  page,
}) => {
  const { posts, queries, registrations, errors } = await setup(page);
  const source = "aidash://remote/retained-source";
  registrations.first.push(
    registration("first", source, {
      endpoint: "https://remote.example",
      key_id: "a".repeat(43),
      enabled: false,
    }),
  );
  await page.goto("/settings?view=nodes");
  const first = page.locator('[data-lifecycle-node="first"]');
  const second = page.locator('[data-lifecycle-node="second"]');
  const keys = page.locator("section.panel").filter({
    has: page.getByRole("heading", { name: "Deleted Node keys", exact: true }),
  });
  await expect(keys.getByRole("button", { name: "Review keys" })).toHaveCount(
    0,
  );
  await expect(
    first.getByRole("button", { name: "Delete Node", exact: true }),
  ).toHaveCount(0);
  await second.getByRole("button", { name: "Make default" }).click();
  await expect(second).toContainText("Default");
  await expect(first).toContainText(
    "Logical stored data (shared bytes may be counted more than once): 4,096 bytes",
  );
  await page
    .locator('[data-node="first"]')
    .getByRole("button", { name: "Work here" })
    .click();
  await first.getByRole("button", { name: "Delete Node", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Delete Node", exact: true });
  await expect(dialog).toContainText(
    "Logical stored data (shared bytes may be counted more than once): 4,096 bytes",
  );
  await expect(
    dialog.getByRole("button", { name: "Delete Node", exact: true }),
  ).toBeDisabled();
  await dialog.getByLabel("Type the Node name to confirm").fill("first");
  await dialog
    .getByRole("button", { name: "Delete Node", exact: true })
    .click();
  await expect(dialog).toBeHidden();
  await expect(first).toContainText("Deleted");
  await expect(first).toContainText("2099");
  await expect(first).toContainText(
    "Retained logical data (shared bytes may be counted more than once): 4,096 bytes",
  );
  await expect(
    second.getByRole("button", { name: "Delete Node", exact: true }),
  ).toHaveCount(0);
  await openAccountMenu(page);
  await expect(page.getByTestId("node-selector")).toHaveValue("second");
  await expect(page.getByTestId("node-selector").locator("option")).toHaveCount(
    1,
  );
  await page.keyboard.press("Escape");
  // The same mounted panel must refresh after deletion, without navigation,
  // refocus or reload. Selecting it opens the existing foreign record controls.
  await expect(keys.getByText("Home", { exact: true })).toBeVisible();
  await keys.getByRole("button", { name: "Review keys" }).click();
  await expect(keys.getByText(source, { exact: true })).toBeVisible();
  await expect(
    keys.getByRole("button", { name: "Manage key", exact: true }),
  ).toBeVisible();
  await first
    .getByRole("button", { name: "Restore Node", exact: true })
    .click();
  await expect(page.locator('[data-node="first"]')).toBeVisible();
  await expect(keys.getByRole("button", { name: "Review keys" })).toHaveCount(
    0,
  );
  await expect(keys.getByText(source, { exact: true })).toHaveCount(0);
  await expect(
    keys.getByRole("button", { name: "Manage key", exact: true }),
  ).toHaveCount(0);
  expect(posts.map((post) => post.path)).toEqual([
    "/api/tenants/alpha/nodes/second/default",
    "/api/tenants/alpha/nodes/first/deletion",
    "/api/tenants/alpha/nodes/first/restore",
  ]);
  expect(posts[1].body).toEqual({ confirmation: "first" });
  expect(queries.some((url) => url.search === "")).toBe(true);
  expect(
    queries.some(
      (url) =>
        url.searchParams.get("include_deleted") === "true" &&
        url.searchParams.get("limit") === "25",
    ),
  ).toBe(true);
  expect(errors).toEqual([]);
});

test("deleted Node management reports restore conflicts and restricts administrator deletions", async ({
  page,
}) => {
  await setup(page, {
    retained: [
      deleted("recoverable"),
      deleted("administrator-deleted", "deployment_administrator"),
    ],
    restoreConflict: true,
  });
  await page.goto("/settings?view=nodes");
  const recoverable = page.locator('[data-lifecycle-node="recoverable"]');
  await recoverable
    .getByRole("button", { name: "Restore Node", exact: true })
    .click();
  await expect(page.getByRole("alert")).toContainText("current Node capacity");
  const restricted = page.locator(
    '[data-lifecycle-node="administrator-deleted"]',
  );
  await expect(restricted).toContainText(
    "Only a Deployment Administrator can restore",
  );
  await expect(
    restricted.getByRole("button", { name: "Restore Node", exact: true }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("button", { name: "Purge Node now", exact: true }),
  ).toHaveCount(0);
});

test("a Deployment Administrator explicitly opens a Tenant's Node management and requests purge", async ({
  page,
}) => {
  const { posts, queries, errors } = await setup(page, {
    administrator: true,
    offering: "cloud",
    retained: [
      {
        ...deleted("recoverable", "deployment_administrator"),
        retained_storage_bytes: 8192,
      },
    ],
  });
  await page.goto("/trust?view=authorization");
  await expect(
    page.getByRole("heading", { name: "Node lifecycle", exact: true }),
  ).toHaveCount(0);
  await page.getByRole("button", { name: "Manage Nodes", exact: true }).click();
  const retained = page.locator('[data-lifecycle-node="recoverable"]');
  // Restore is Tenant administration; the administrator only purges (ADR 0083, ADR 0102).
  await expect(
    retained.getByRole("button", { name: "Restore Node", exact: true }),
  ).toHaveCount(0);
  await retained
    .getByRole("button", { name: "Purge Node now", exact: true })
    .click();
  const dialog = page.getByRole("dialog", {
    name: "Purge Node permanently",
    exact: true,
  });
  await expect(dialog).toContainText(
    "Retained logical data (shared bytes may be counted more than once): 8,192 bytes",
  );
  await expect(dialog).toContainText(
    "Storage charges continue under the current Cloud billing terms",
  );
  await dialog.getByLabel("Type the Node name to confirm").fill("recoverable");
  await dialog
    .getByRole("button", { name: "Purge Node permanently", exact: true })
    .click();
  await expect(retained).toContainText("Deleting");
  await expect(retained).toContainText("storage unavailable");
  await expect(retained).toContainText("3");
  await expect(
    retained.getByRole("button", { name: "Restore Node", exact: true }),
  ).toHaveCount(0);
  expect(posts.map((post) => post.path)).toEqual([
    "/api/tenants/alpha/nodes/recoverable/purge",
  ]);
  expect(
    queries.every((url) => url.pathname === "/api/tenants/alpha/nodes"),
  ).toBe(true);
  expect(errors).toEqual([]);
});

test("an ordinary member has live selection and no Node lifecycle controls or management reads", async ({
  page,
}) => {
  const { queries } = await setup(page, {
    member: true,
    retained: [deleted("hidden")],
  });
  await page.goto("/settings?view=nodes");
  await expect(page.locator("[data-node]")).toHaveCount(2);
  await expect(
    page.getByRole("heading", { name: "Node lifecycle", exact: true }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("heading", { name: "Known registration key", exact: true }),
  ).toHaveCount(0);
  expect(queries.every((url) => !url.searchParams.has("include_deleted"))).toBe(
    true,
  );
});

test("the node.update allowlist permits changing the default without deletion-management access", async ({
  page,
}) => {
  const { queries } = await setup(page, { updateOnly: true });
  await page.goto("/settings?view=nodes");
  const second = page.locator('[data-lifecycle-node="second"]');
  await second
    .getByRole("button", { name: "Make default", exact: true })
    .click();
  await expect(second).toContainText("Default");
  await expect(
    page.getByRole("button", { name: "Delete Node", exact: true }),
  ).toHaveCount(0);
  expect(queries.every((url) => !url.searchParams.has("include_deleted"))).toBe(
    true,
  );
});

test("Node management pages retained records and offers no recovery for purged or expired Nodes", async ({
  page,
}) => {
  const purged = deleted("permanent");
  purged.state = "purged";
  purged.storage_retained_until_purge = false;
  purged.deletion!.purged_at = created;
  const expired = deleted("expired");
  expired.deletion!.purge_after = "2020-11-20T00:00:00Z";
  const { queries } = await setup(page, {
    retained: [
      ...Array.from({ length: 23 }, (_, index) => deleted(`retained-${index}`)),
      purged,
      expired,
    ],
  });
  await page.goto("/settings?view=nodes");
  const panel = page
    .getByRole("heading", { name: "Node lifecycle", exact: true })
    .locator("xpath=ancestor::section[1]");
  await expect(page.locator("[data-lifecycle-node]")).toHaveCount(25);
  await panel.getByRole("button", { name: "Next page", exact: true }).click();
  await expect(page.locator("[data-lifecycle-node]")).toHaveCount(2);
  const permanent = page.locator('[data-lifecycle-node="permanent"]');
  await expect(permanent).toContainText("Purged");
  await expect(permanent).toContainText(
    "Logical stored data (shared bytes may be counted more than once): 0 bytes",
  );
  await expect(permanent.getByRole("button")).toHaveCount(0);
  await expect(page.locator('[data-lifecycle-node="expired"]')).toContainText(
    "The restore deadline has passed",
  );
  await expect(
    page.getByRole("button", { name: "Restore Node", exact: true }),
  ).toHaveCount(0);
  await expect(
    panel.getByRole("button", { name: "Next page", exact: true }),
  ).toBeDisabled();
  expect(
    queries.some(
      (url) =>
        url.searchParams.get("offset") === "25" &&
        url.searchParams.get("limit") === "25",
    ),
  ).toBe(true);
  await panel
    .getByRole("button", { name: "Previous page", exact: true })
    .click();
  await expect(page.locator("[data-lifecycle-node]")).toHaveCount(25);
});

test("an unavailable measured amount cannot become zero or confirm deletion", async ({
  page,
}) => {
  const { posts } = await setup(page, { measurement: null });
  await page.goto("/settings?view=nodes");
  const row = page.locator('[data-lifecycle-node="second"]');
  await expect(row).toContainText("Stored amount is unavailable");
  await expect(row).not.toContainText(
    "Logical stored data (shared bytes may be counted more than once): 0 bytes",
  );
  await row.getByRole("button", { name: "Delete Node", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Delete Node", exact: true });
  await dialog.getByLabel("Type the Node name to confirm").fill("second");
  await expect(dialog).toContainText("Stored amount is unavailable");
  await expect(
    dialog.getByRole("button", { name: "Delete Node", exact: true }),
  ).toBeDisabled();
  expect(posts).toEqual([]);
});

for (const [offering, notice] of [
  ["self-hosted", "Self-hosted has no Aidash usage bill"],
  ["cloud", "Storage charges continue under the current Cloud billing terms"],
  ["dedicated", "Dedicated meters and reports usage under your contract"],
  [null, "Current Offering is unavailable"],
] as const) {
  test(`Node storage explains the actual current Offering: ${offering ?? "unavailable"}`, async ({
    page,
  }) => {
    await setup(page, { offering });
    await page.goto("/settings?view=nodes");
    const row = page.locator('[data-lifecycle-node="second"]');
    await row.getByRole("button", { name: "Delete Node", exact: true }).click();
    const dialog = page.getByRole("dialog", {
      name: "Delete Node",
      exact: true,
    });
    await expect(dialog).toContainText(notice);
    await expect(dialog).toContainText(
      "If the Tenant itself is deleted, its existing storage exemption still applies",
    );
    if (offering === null) {
      await expect(dialog).not.toContainText("Storage charges continue");
      await expect(dialog).not.toContainText(
        "Self-hosted has no Aidash usage bill",
      );
    }
  });
}

test("an empty receiver Tool Ask page continues to Home asks", async ({
  page,
}) => {
  await setup(page, { toolAsks: true });
  const source = `${deployment}/sibling`;
  const cursors: Array<string | null> = [];
  await page.route("**/tool-asks**", (route) => {
    const cursor = new URL(route.request().url()).searchParams.get("cursor");
    cursors.push(cursor);
    return route.fulfill({
      json:
        cursor === "home"
          ? {
              asks: [
                {
                  side: "home",
                  id: "grant-id",
                  run_id: "run-id",
                  grant_id: "grant-id",
                  task_id: "task-id",
                  task_title: "Home task",
                  tool: "fetch_records",
                  key: "fetch_records",
                  call: "call-id",
                  paused_since: null,
                },
              ],
            }
          : { asks: [], next_cursor: "home" },
    });
  });

  await page.goto("/settings?view=nodes");
  const registration = page.locator(`[data-registration="${source}"]`);
  await registration.getByText("Federation tools", { exact: true }).click();
  const asks = registration.locator("[data-tool-asks]");
  await expect(
    asks.getByText("No waiting calls found on this page."),
  ).toBeVisible();
  await asks.getByRole("button", { name: "Next page", exact: true }).click();
  await expect(asks.getByText("fetch_records", { exact: true })).toBeVisible();
  await expect(
    asks.getByRole("button", { name: "Next page", exact: true }),
  ).toBeDisabled();
  expect(cursors).toEqual([null, "home"]);
});

test("Node Data section manages Collections, Rules, Violations, Records, and History", async ({
  page,
}) => {
  const { errors } = await setup(page, { nodeAdmin: true });
  type GqlRule = {
    id: string;
    collectionId: string;
    fieldPath: string;
    kind: "UNIQUE" | "REQUIRED" | "TYPE" | "REFERENCE";
    valueType: "TEXT" | "NUMBER" | "INTEGER" | "BOOLEAN" | "DATETIME" | null;
    targetCollectionId: string | null;
    targetCollectionName: string | null;
    createdBy: string;
    createdAt: string;
  };
  type GqlCollection = {
    id: string;
    node: string;
    name: string;
    retentionDays: number | null;
    createdBy: string;
    createdAt: string;
    deletedAt: string | null;
    deletedBy: string | null;
    purgeAfter: string | null;
    rules: GqlRule[];
  };
  type GqlRecord = {
    id: string;
    collectionId: string;
    version: number;
    data: Record<string, unknown>;
    createdBy: string;
    createdAt: string;
    updatedBy: string;
    updatedAt: string;
    deletedAt: string | null;
    deletedBy: string | null;
    purgeAfter: string | null;
  };

  const collections: GqlCollection[] = [
    {
      id: "col-customers",
      node: "first",
      name: "customers",
      retentionDays: 365,
      createdBy: "oidc:alice",
      createdAt: created,
      deletedAt: null,
      deletedBy: null,
      purgeAfter: null,
      rules: [],
    },
    {
      id: "col-legacy",
      node: "first",
      name: "legacy",
      retentionDays: null,
      createdBy: "oidc:alice",
      createdAt: created,
      deletedAt: "2026-10-22T00:00:00Z",
      deletedBy: "oidc:alice",
      purgeAfter: "2026-11-21T00:00:00Z",
      rules: [],
    },
  ];
  const records: GqlRecord[] = Array.from({ length: 21 }, (_, index) => ({
    id: `rec-${String(index + 1).padStart(2, "0")}`,
    collectionId: "col-customers",
    version: index === 0 ? 2 : 1,
    data: { email: `user${index + 1}@example.test`, amount: index + 10 },
    createdBy: "oidc:alice",
    createdAt: created,
    updatedBy: "oidc:alice",
    updatedAt: "2026-10-25T12:00:00Z",
    deletedAt: null,
    deletedBy: null,
    purgeAfter: null,
  }));
  const deletedRecord: GqlRecord = {
    id: "rec-deleted",
    collectionId: "col-customers",
    version: 3,
    data: { email: "gone@example.test", amount: 0 },
    createdBy: "oidc:alice",
    createdAt: created,
    updatedBy: "oidc:alice",
    updatedAt: "2026-10-26T00:00:00Z",
    deletedAt: "2026-10-26T00:00:00Z",
    deletedBy: "oidc:alice",
    purgeAfter: "2027-01-24T00:00:00Z",
  };
  records.push(deletedRecord);

  const gqlCalls: Array<{
    query: string;
    variables: Record<string, unknown>;
  }> = [];
  let nextRuleSeq = 1;

  await page.route("**/api/app", async (route) => {
    const body = route.request().postDataJSON() as {
      query: string;
      variables: Record<string, unknown>;
    };
    gqlCalls.push(body);
    const { query, variables } = body;

    if (query.includes("query NodeCollections")) {
      const includeDeleted = variables.includeDeleted === true;
      return route.fulfill({
        json: {
          data: {
            collections: includeDeleted
              ? collections
              : collections.filter((item) => item.deletedAt === null),
          },
        },
      });
    }
    if (query.includes("mutation CreateCollection")) {
      const added: GqlCollection = {
        id: `col-${String(variables.name)}`,
        node: String(variables.node),
        name: String(variables.name),
        retentionDays: (variables.retentionDays as number | null) ?? null,
        createdBy: "oidc:alice",
        createdAt: created,
        deletedAt: null,
        deletedBy: null,
        purgeAfter: null,
        rules: [],
      };
      collections.push(added);
      return route.fulfill({ json: { data: { createCollection: added } } });
    }
    if (query.includes("mutation DeleteCollection")) {
      const target = collections.find((item) => item.id === variables.id)!;
      target.deletedAt = "2026-10-27T00:00:00Z";
      target.deletedBy = "oidc:alice";
      target.purgeAfter = "2026-11-26T00:00:00Z";
      return route.fulfill({
        json: {
          data: {
            deleteCollection: {
              id: target.id,
              deletedAt: target.deletedAt,
              purgeAfter: target.purgeAfter,
            },
          },
        },
      });
    }
    if (query.includes("mutation RestoreCollection")) {
      const target = collections.find((item) => item.id === variables.id)!;
      target.deletedAt = null;
      target.deletedBy = null;
      target.purgeAfter = null;
      return route.fulfill({
        json: {
          data: {
            restoreCollection: {
              id: target.id,
              name: target.name,
              deletedAt: null,
            },
          },
        },
      });
    }
    if (query.includes("query CollectionRecords")) {
      const includeDeleted = variables.includeDeleted === true;
      const limit = Number(variables.limit ?? 20);
      const offset = Number(variables.offset ?? 0);
      const matching = records.filter(
        (item) =>
          item.collectionId === variables.collectionId &&
          (includeDeleted || item.deletedAt === null),
      );
      return route.fulfill({
        json: {
          data: {
            records: {
              records: matching.slice(offset, offset + limit),
              total: matching.length,
              limit,
              offset,
              references: {},
            },
          },
        },
      });
    }
    if (query.includes("mutation RestoreRecord")) {
      const target = records.find((item) => item.id === variables.id)!;
      target.deletedAt = null;
      target.deletedBy = null;
      target.purgeAfter = null;
      target.version += 1;
      return route.fulfill({
        json: {
          data: {
            restoreRecord: {
              record: {
                id: target.id,
                collectionId: target.collectionId,
                version: target.version,
                deletedAt: null,
                purgeAfter: null,
              },
              version: target.version,
              changedFields: [],
            },
          },
        },
      });
    }
    if (query.includes("query RecordVersions")) {
      return route.fulfill({
        json: {
          data: {
            recordVersions: [
              {
                id: "ver-2",
                recordId: String(variables.recordId),
                collectionId: String(variables.collectionId),
                version: 2,
                changeKind: "UPDATED",
                data: { email: "user1@example.test", amount: 10 },
                changedFields: ["amount"],
                provenance: {
                  changedBy: "oidc:alice",
                  changedAt: "2026-10-25T12:00:00Z",
                  runId: "run-42",
                  appVersionId: "appver-7",
                  scriptToolVersion: "1.2.3",
                  causeEventId: "evt-99",
                },
                evidence: { reason: "reconciled" },
              },
              {
                id: "ver-1",
                recordId: String(variables.recordId),
                collectionId: String(variables.collectionId),
                version: 1,
                changeKind: "INSERTED",
                data: { email: "user1@example.test", amount: 5 },
                changedFields: ["email", "amount"],
                provenance: {
                  changedBy: "oidc:alice",
                  changedAt: created,
                  runId: null,
                  appVersionId: null,
                  scriptToolVersion: null,
                  causeEventId: null,
                },
                evidence: {},
              },
            ],
          },
        },
      });
    }
    if (query.includes("mutation SetCollectionRule")) {
      const collection = collections.find(
        (item) => item.id === variables.collectionId,
      )!;
      const target = collections.find(
        (item) => item.id === variables.targetCollectionId,
      );
      const added: GqlRule = {
        id: `rule-${nextRuleSeq++}`,
        collectionId: collection.id,
        fieldPath: String(variables.fieldPath),
        kind: variables.ruleKind as GqlRule["kind"],
        valueType: (variables.valueType as GqlRule["valueType"]) ?? null,
        targetCollectionId: target?.id ?? null,
        targetCollectionName: target?.name ?? null,
        createdBy: "oidc:alice",
        createdAt: created,
      };
      collection.rules.push(added);
      return route.fulfill({ json: { data: { setCollectionRule: added } } });
    }
    if (query.includes("mutation RemoveCollectionRule")) {
      const collection = collections.find(
        (item) => item.id === variables.collectionId,
      )!;
      collection.rules = collection.rules.filter(
        (item) => item.id !== variables.ruleId,
      );
      return route.fulfill({
        json: { data: { removeCollectionRule: true } },
      });
    }
    if (query.includes("query CollectionRuleViolations")) {
      return route.fulfill({
        json: {
          data: {
            collectionRuleViolations: [
              {
                recordId: "rec-01",
                ruleId: "rule-1",
                fieldPath: "email",
                ruleKind: "REQUIRED",
                message: "Missing required field email",
              },
            ],
          },
        },
      });
    }
    return route.fulfill({ json: { data: {} } });
  });

  await page.goto("/settings?view=nodes");
  const section = page.locator('[data-node-data="first"]');
  await expect(section).toBeVisible();
  await expect(section.locator('[data-collection="customers"]')).toContainText(
    "365 Days",
  );
  // No manual JSON Record editor anywhere in the Data section (#1655 decision 26).
  await expect(section.locator("textarea")).toHaveCount(0);

  // Create collection
  await section.getByLabel("Collection name", { exact: true }).fill("orders");
  await section
    .getByLabel("Retention days (optional)", { exact: true })
    .fill("180");
  await section
    .getByRole("button", { name: "Create collection", exact: true })
    .click();
  await expect(section.locator('[data-collection="orders"]')).toContainText(
    "180 Days",
  );
  await expect(
    section.locator('[data-selected-collection="orders"]'),
  ).toBeVisible();

  // Delete newly created collection and restore the legacy deleted collection
  await section
    .locator('[data-collection="orders"]')
    .getByRole("button", { name: "Delete", exact: true })
    .click();
  await expect(section.locator('[data-collection="orders"]')).toHaveCount(0);
  await section.locator("[data-deleted-collections] > summary").click();
  await expect(section).toContainText(
    "Deleted collections can be restored for 30 days",
  );
  await expect(
    section.locator('[data-deleted-collection="orders"]'),
  ).toBeVisible();
  await section
    .locator('[data-deleted-collection="legacy"]')
    .getByRole("button", { name: "Restore", exact: true })
    .click();
  await expect(section.locator('[data-collection="legacy"]')).toBeVisible();

  // Select customers and inspect paginated Records + deleted toggle + restore
  await section
    .locator('[data-collection="customers"]')
    .getByRole("button", { name: "Select", exact: true })
    .click();
  await expect(section.locator("[data-record]")).toHaveCount(20);
  await expect(section).toContainText("Total: 21");
  await expect(section.locator('[data-record="rec-01"]')).toContainText(
    "user1@example.test",
  );
  await expect(section.locator('[data-record="rec-01"]')).toContainText(
    "oidc:alice",
  );

  await section.getByRole("button", { name: "Next page", exact: true }).click();
  await expect(section.locator("[data-record]")).toHaveCount(1);
  await expect(section.locator('[data-record="rec-21"]')).toBeVisible();
  await section
    .getByRole("button", { name: "Previous page", exact: true })
    .click();
  await expect(section.locator("[data-record]")).toHaveCount(20);

  await section.getByLabel("Show deleted records", { exact: true }).check();
  await expect(section).toContainText(
    "Deleted records can be restored for 90 days",
  );
  await section.getByRole("button", { name: "Next page", exact: true }).click();
  const deletedRow = section.locator('[data-record="rec-deleted"]');
  await expect(deletedRow).toContainText("Deleted");
  await expect(deletedRow).toContainText("Purge after");
  await deletedRow
    .getByRole("button", { name: "Restore", exact: true })
    .click();
  await expect(deletedRow).not.toContainText("Deleted");

  // Clicking a record switches to History with provenance & evidence
  await section
    .getByRole("button", { name: "Previous page", exact: true })
    .click();
  await section
    .locator('[data-record="rec-01"]')
    .getByRole("button", { name: "rec-01", exact: true })
    .click();
  const v2 = section.locator('[data-record-version="2"]');
  await expect(v2).toContainText("Updated");
  await expect(v2).toContainText("run-42");
  await expect(v2).toContainText("appver-7");
  await expect(v2).toContainText("1.2.3");
  await expect(v2).toContainText("evt-99");
  await expect(v2).toContainText("reconciled");
  await expect(v2).toContainText("amount");

  // Rules & violations tab: REQUIRED, TYPE, REFERENCE, remove, and violations
  await section.getByRole("tab", { name: "Rules & violations" }).click();
  await expect(section.locator("[data-rule-violations]")).toContainText(
    "Missing required field email",
  );
  await expect(section.locator("[data-rule-violations]")).toContainText(
    "rec-01",
  );

  await section.getByLabel("Field path", { exact: true }).fill("email");
  await section
    .getByLabel("Rule kind", { exact: true })
    .selectOption("REQUIRED");
  await section.getByRole("button", { name: "Add rule", exact: true }).click();
  await expect(section.locator('[data-rule="rule-1"]')).toContainText("email");

  await section.getByLabel("Field path", { exact: true }).fill("amount");
  await section.getByLabel("Rule kind", { exact: true }).selectOption("TYPE");
  await section
    .getByLabel("Value type", { exact: true })
    .selectOption("INTEGER");
  await section.getByRole("button", { name: "Add rule", exact: true }).click();
  await expect(section.locator('[data-rule="rule-2"]')).toContainText(
    "Integer",
  );

  await section.getByLabel("Field path", { exact: true }).fill("legacy_id");
  await section
    .getByLabel("Rule kind", { exact: true })
    .selectOption("REFERENCE");
  await section
    .getByLabel("Target collection", { exact: true })
    .selectOption("col-legacy");
  await section.getByRole("button", { name: "Add rule", exact: true }).click();
  await expect(section.locator('[data-rule="rule-3"]')).toContainText(
    "→ legacy",
  );

  await section
    .locator('[data-rule="rule-2"]')
    .getByRole("button", { name: "Remove", exact: true })
    .click();
  await expect(section.locator('[data-rule="rule-2"]')).toHaveCount(0);

  expect(
    gqlCalls.some(
      (call) =>
        call.query.includes("mutation CreateCollection") &&
        call.variables.name === "orders" &&
        call.variables.retentionDays === 180,
    ),
  ).toBe(true);
  expect(
    gqlCalls.some(
      (call) =>
        call.query.includes("mutation SetCollectionRule") &&
        call.variables.ruleKind === "TYPE" &&
        call.variables.valueType === "INTEGER",
    ),
  ).toBe(true);
  expect(
    gqlCalls.some(
      (call) =>
        call.query.includes("mutation SetCollectionRule") &&
        call.variables.ruleKind === "REFERENCE" &&
        call.variables.targetCollectionId === "col-legacy",
    ),
  ).toBe(true);
  await expect(section.locator("textarea")).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("Node Data section hides admin controls when node.administer is absent", async ({
  page,
}) => {
  const { errors } = await setup(page, { member: true });
  const gqlCalls: Array<{
    query: string;
    variables: Record<string, unknown>;
  }> = [];

  await page.route("**/api/app", async (route) => {
    const body = route.request().postDataJSON() as {
      query: string;
      variables: Record<string, unknown>;
    };
    gqlCalls.push(body);
    if (body.query.includes("query NodeCollections")) {
      return route.fulfill({
        json: {
          data: {
            collections: [
              {
                id: "col-notes",
                node: "first",
                name: "notes",
                retentionDays: null,
                createdBy: "oidc:alice",
                createdAt: created,
                deletedAt: null,
                deletedBy: null,
                purgeAfter: null,
                rules: [
                  {
                    id: "rule-1",
                    collectionId: "col-notes",
                    fieldPath: "title",
                    kind: "REQUIRED",
                    valueType: null,
                    targetCollectionId: null,
                    targetCollectionName: null,
                    createdBy: "oidc:alice",
                    createdAt: created,
                  },
                ],
              },
            ],
          },
        },
      });
    }
    if (body.query.includes("query CollectionRecords")) {
      const includeDeleted = body.variables.includeDeleted === true;
      return route.fulfill({
        json: {
          data: {
            records: {
              records: includeDeleted
                ? [
                    {
                      id: "rec-del",
                      collectionId: "col-notes",
                      version: 2,
                      data: { title: "Removed note" },
                      createdBy: "oidc:alice",
                      createdAt: created,
                      updatedBy: "oidc:alice",
                      updatedAt: created,
                      deletedAt: created,
                      deletedBy: "oidc:alice",
                      purgeAfter: "2027-01-24T00:00:00Z",
                    },
                  ]
                : [],
              total: includeDeleted ? 1 : 0,
              limit: 20,
              offset: 0,
              references: {},
            },
          },
        },
      });
    }
    return route.fulfill({ json: { data: {} } });
  });

  await page.goto("/settings?view=nodes");
  const section = page.locator('[data-node-data="first"]');
  await expect(section.locator('[data-collection="notes"]')).toBeVisible();
  await expect(
    section.getByRole("button", { name: "Create collection", exact: true }),
  ).toHaveCount(0);
  await expect(
    section.getByRole("button", { name: "Delete", exact: true }),
  ).toHaveCount(0);
  await expect(section.locator("[data-deleted-collections]")).toHaveCount(0);

  await section
    .locator('[data-collection="notes"]')
    .getByRole("button", { name: "Select", exact: true })
    .click();
  await section.getByLabel("Show deleted records", { exact: true }).check();
  await expect(section.locator('[data-record="rec-del"]')).toContainText(
    "Deleted",
  );
  await expect(
    section.getByRole("button", { name: "Restore", exact: true }),
  ).toHaveCount(0);

  await section.getByRole("tab", { name: "Rules & violations" }).click();
  await expect(section.locator('[data-rule="rule-1"]')).toContainText("title");
  await expect(
    section.getByRole("button", { name: "Add rule", exact: true }),
  ).toHaveCount(0);
  await expect(
    section.getByRole("button", { name: "Remove", exact: true }),
  ).toHaveCount(0);
  await expect(section.locator("[data-rule-violations]")).toHaveCount(0);
  await expect(section.locator("textarea")).toHaveCount(0);

  expect(
    gqlCalls.some(
      (call) =>
        call.query.includes("query NodeCollections") &&
        call.variables.includeDeleted === true,
    ),
  ).toBe(false);
  expect(
    gqlCalls.some((call) =>
      call.query.includes("query CollectionRuleViolations"),
    ),
  ).toBe(false);
  expect(errors).toEqual([]);
});

test("Node Data section surfaces GraphQL extension code, message, and details", async ({
  page,
}) => {
  const { errors } = await setup(page, { nodeAdmin: true });
  await page.route("**/api/app", async (route) => {
    const body = route.request().postDataJSON() as { query: string };
    if (body.query.includes("mutation CreateCollection")) {
      return route.fulfill({
        json: {
          errors: [
            {
              message: "Duplicate collection name",
              extensions: {
                code: "DUPLICATE_KEY",
                details: [{ name: "orders" }],
              },
            },
          ],
        },
      });
    }
    return route.fulfill({ json: { data: { collections: [] } } });
  });

  await page.goto("/settings?view=nodes");
  const section = page.locator('[data-node-data="first"]');
  await section.getByLabel("Collection name", { exact: true }).fill("orders");
  await section
    .getByRole("button", { name: "Create collection", exact: true })
    .click();
  const alert = section.getByRole("alert");
  await expect(alert).toContainText("DUPLICATE_KEY");
  await expect(alert).toContainText("Duplicate collection name");
  await expect(alert).toContainText("orders");
  expect(errors).toEqual([]);
});

async function restoreFromTrash(
  page: Page,
  outcome:
    | "lost"
    | "revoked"
    | "conflict"
    | "refused"
    | "preflight"
    | "malformed"
    | "busy",
) {
  const { errors } = await setup(page);
  const requests: unknown[] = [];
  const reads: string[] = [];
  const path = "books/page.txt";
  await page.route("**/api/nodes/first/drive/file?*", (route) => {
    const url = new URL(route.request().url());
    expect(url.searchParams.get("path")).toBe(path);
    expect(url.searchParams.get("version")).toBe("3");
    return outcome === "preflight"
      ? route.fulfill({ status: 503, json: { error: "Cannot check the file" } })
      : route.fulfill({ status: 404, json: { error: "No file" } });
  });
  await page.route(/\/api\/nodes\/first\/drive(\?.*)?$/, (route) => {
    const request = route.request();
    if (request.method() === "POST") {
      requests.push(request.postDataJSON());
      if (outcome === "refused")
        return route.fulfill({ status: 409, json: { error: "Trash expired" } });
      if (outcome === "conflict")
        return route.fulfill({ json: { status: "conflict", paths: [path] } });
      if (outcome === "revoked")
        return route.fulfill({ status: 502, body: "Gateway error" });
      if (outcome === "malformed")
        return route.fulfill({ json: { status: "published" } });
      if (outcome === "busy")
        return route.fulfill({ status: 503, json: { error: "POLICY_BUSY" } });
      return route.abort("connectionreset");
    }
    const query = new URL(request.url()).searchParams;
    reads.push(query.toString());
    if (requests.length && outcome === "revoked")
      return route.fulfill({ status: 403, json: { error: "Revoked" } });
    const published = requests.length > 0 && outcome === "lost";
    const latest = !query.has("version") && !query.has("after");
    return route.fulfill({
      json: {
        drive: { closed: false, head: published ? 4 : 3 },
        files:
          published && latest && query.get("prefix") === "books"
            ? [{ path, size: 8, media_type: "text/plain", added_in_version: 4 }]
            : [],
        versions: [{ version: 2, author: "alice", created_at: created }],
        trash: published
          ? []
          : [{ id: "trash-entry", path, expires_at: created }],
        drive_bytes: 8,
        scratch_capacity_bytes: null,
        scratch_bytes: null,
        can_write: true,
        can_administer: false,
        next_after: null,
        index_confirmations: [],
      },
    });
  });
  await page.goto("/settings?view=nodes");
  if (outcome === "lost") {
    // A cached historical listing cannot confirm the current file.
    await page
      .locator("select")
      .filter({ hasText: "2 · alice" })
      .selectOption("2");
    await expect.poll(() => reads.at(-1)).toBe("version=2");
  }
  await page
    .locator("summary")
    .filter({ hasText: /^Trash$/ })
    .click();
  await page.getByRole("button", { name: "Restore", exact: true }).click();
  return { errors, requests, reads };
}

const unconfirmedRestore = "Could not confirm whether the file was restored.";
const restoreRequest = {
  action: "restore",
  id: "trash-entry",
  base_version: "new",
};

test("a lost Drive restore response opens the current folder without resending", async ({
  page,
}) => {
  const { requests, reads, errors } = await restoreFromTrash(page, "lost");
  await expect(
    page.getByText(unconfirmedRestore, { exact: false }),
  ).toBeVisible();
  await expect(page.getByText("page.txt", { exact: true })).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Restore", exact: true }),
  ).toHaveCount(0);
  expect(requests).toEqual([restoreRequest]);
  expect(reads.at(-1)).toBe("prefix=books");
  expect(errors).toEqual([]);
});

test("a revoked Drive read after an uncertain restore hides cached trash", async ({
  page,
}) => {
  const { requests, errors } = await restoreFromTrash(page, "revoked");
  await expect(
    page.getByText(unconfirmedRestore, { exact: false }),
  ).toBeVisible();
  await expect(page.getByText("books/page.txt", { exact: true })).toHaveCount(
    0,
  );
  await page.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect(
    page.getByText(unconfirmedRestore, { exact: false }),
  ).toBeVisible();
  expect(requests).toEqual([restoreRequest]);
  expect(errors).toEqual([]);
});

test("a Drive restore with an incomplete receipt reads the current folder once", async ({
  page,
}) => {
  const { requests, reads, errors } = await restoreFromTrash(page, "malformed");
  await expect(
    page.getByText(unconfirmedRestore, { exact: false }),
  ).toBeVisible();
  await expect.poll(() => reads.at(-1)).toBe("prefix=books");
  expect(reads.filter((query) => query === "prefix=books")).toHaveLength(1);
  expect(requests).toEqual([restoreRequest]);
  expect(errors).toEqual([]);
});

for (const [outcome, message] of [
  ["conflict", "Files changed since the version you used."],
  ["refused", "Trash expired"],
  ["preflight", "Cannot check the file"],
  ["busy", "The change was not applied"],
] as const) {
  test(`a Drive restore with a known ${outcome} is not ambiguous`, async ({
    page,
  }) => {
    const { requests, errors } = await restoreFromTrash(page, outcome);
    await expect(page.getByText(message, { exact: false })).toBeVisible();
    await expect(
      page.getByText(unconfirmedRestore, { exact: false }),
    ).toHaveCount(0);
    expect(requests).toEqual(outcome === "preflight" ? [] : [restoreRequest]);
    expect(errors).toEqual([]);
  });
}

test("an uncertain Drive upload receipt refreshes the open folder without another upload", async ({
  page,
}) => {
  const { errors } = await setup(page);
  const id = "11111111-1111-4111-8111-111111111111";
  const transfers: string[] = [];
  const publications: unknown[] = [];
  await page.route("**/api/uploads**", (route) => {
    const request = route.request();
    transfers.push(request.method());
    if (request.method() === "POST")
      return route.fulfill({
        status: 201,
        headers: {
          "Tus-Resumable": "1.0.0",
          Location: `/api/uploads/${id}`,
          "Upload-Offset": "0",
        },
      });
    return route.fulfill({
      status: 204,
      headers: {
        "Tus-Resumable": "1.0.0",
        "Upload-Offset": String(request.postDataBuffer()?.length ?? 0),
      },
    });
  });
  await page.route("**/api/nodes/first/drive/file?*", (route) =>
    route.fulfill({ status: 404, json: { error: "No file" } }),
  );
  await page.route("**/api/nodes/first/drive/uploads", (route) => {
    publications.push(route.request().postDataJSON());
    return route.fulfill({
      status: 409,
      json: { error: "DRIVE_PUBLICATION_UNCONFIRMED" },
    });
  });
  await page.route(/\/api\/nodes\/first\/drive(\?.*)?$/, (route) => {
    const published = publications.length > 0;
    return route.fulfill({
      json: {
        drive: { closed: false, head: published ? 4 : 3 },
        files: published
          ? [
              {
                path: "page.txt",
                size: 3,
                media_type: "text/plain",
                added_in_version: 4,
              },
            ]
          : [],
        versions: [],
        trash: [],
        drive_bytes: published ? 3 : 0,
        scratch_capacity_bytes: null,
        scratch_bytes: null,
        can_write: true,
        can_administer: false,
        next_after: null,
        index_confirmations: [],
      },
    });
  });
  await page.goto("/settings?view=nodes");
  await page.getByRole("button", { name: "Upload", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Upload" });
  await dialog.locator('input[type="file"]').setInputFiles({
    name: "page.txt",
    mimeType: "text/plain",
    buffer: Buffer.from("one"),
  });
  await dialog.getByRole("button", { name: "Upload", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(
    page.getByText("Could not confirm whether the file was saved.", {
      exact: false,
    }),
  ).toBeVisible();
  await expect(page.getByText("page.txt", { exact: true })).toBeVisible();
  // The last, empty PATCH waits until the server has assembled the file.
  expect(transfers).toEqual(["POST", "PATCH", "PATCH"]);
  expect(publications).toEqual([
    { upload_id: id, path: "page.txt", base_version: "new", index: true },
  ]);
  expect(errors).toEqual([]);
});

test("Drive retry consent is separate from the publication estimate", async ({
  page,
}) => {
  await setup(page);
  const id = "62162307-3031-46b8-b28f-a66c5b3399cf";
  const attempt = "aeeb5dbe-fe8a-400b-bf11-4ae9c500a10a";
  const writes: unknown[] = [];
  await page.route(/\/api\/nodes\/first\/drive(\?.*)?$/, (route) => {
    if (route.request().method() === "POST") {
      writes.push(route.request().postDataJSON());
      return route.fulfill({ json: { updated: true } });
    }
    return route.fulfill({
      json: {
        drive: { closed: false, head: 6 },
        files: [],
        versions: [],
        trash: [],
        drive_bytes: 0,
        scratch_capacity_bytes: null,
        scratch_bytes: null,
        can_write: true,
        can_administer: false,
        next_after: null,
        index_confirmations: [
          { id: "estimate", version: 5, estimated_micros: 12000000 },
        ],
        index_progress: writes.length
          ? []
          : [{ version: 6, prepared: 39, total: 100 }],
        index_retries: writes.length
          ? []
          : [
              {
                id,
                version: 6,
                path: "reports/notes.txt",
                retry: {
                  attempt,
                  source: "drive",
                  ordinal: 39,
                  target: "search@1.0.0",
                  cost_micros: null,
                },
              },
            ],
      },
    });
  });
  await page.goto("/settings?view=nodes");
  const notice = page.getByRole("region", {
    name: "Indexing paused for Drive version 6",
  });
  const progress = page.getByRole("status").filter({
    hasText: "Preparing the search index for version 6",
  });
  await expect(progress).toContainText("39 / 100 files prepared");
  await expect(progress).toContainText(
    "Search updates when the index is complete",
  );
  await expect(notice).toContainText("reports/notes.txt");
  await expect(notice).toContainText("Drive input 40");
  await expect(notice).toContainText("second charge");
  await notice.getByRole("button", { name: /Allow one retry/ }).click();
  await expect(notice).toHaveCount(0);
  await expect(progress).toHaveCount(0);
  expect(writes).toEqual([
    {
      action: "decide_index_retry",
      id,
      retry: { attempt, decision: "approve" },
    },
  ]);
});
