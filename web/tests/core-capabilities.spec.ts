import { test, expect, type Page } from "@playwright/test";
import { setup } from "./collaboration-fixture";
import { minimalAgentConfig } from "./registry-fixture";

// UI contract fixtures; real execution/authorization is verified by the Rust
// core_capabilities integration suite against PostgreSQL and gVisor.
async function core(page: Page, options: Parameters<typeof setup>[1] = {}) {
  const fixture = await setup(page, {
    subject: true,
    coreCapabilities: true,
    coreVersion: true,
    ...options,
  });
  const calls: { path: string; body: Record<string, unknown> }[] = [];
  const area = {
    id: "area-one",
    thread_id: "thread-one",
    agent_id: "researcher",
    owner: "alice",
    state: "active",
    generation: 1,
    revision: 7,
  };
  const approvals = [
    {
      id: "pending",
      area_id: area.id,
      run_id: "run-0",
      revision: 1,
      kind: "approval",
      state: "pending",
      requester: "alice",
      viewer_is_approver: true,
      targets: ["https://example.org"],
      expires_at: "2099-01-01T00:00:00Z",
    },
    {
      id: "expired",
      area_id: area.id,
      run_id: "run-0",
      revision: 1,
      kind: "approval",
      state: "expired",
      requester: "alice",
      targets: ["https://expired.example.org"],
      expires_at: "2020-01-01T00:00:00Z",
    },
    {
      id: "blocked",
      area_id: area.id,
      run_id: "run-0",
      revision: 1,
      kind: "approval",
      state: "blocked",
      requester: "alice",
      targets: ["https://blocked.example.org"],
      expires_at: "2099-01-01T00:00:00Z",
    },
  ];
  let pythonCalls = 0;
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    const body =
      request.method() === "POST" ? (request.postDataJSON() ?? {}) : {};
    const send = (json: unknown) => route.fulfill({ json });
    if (path === "/api/execution-scopes")
      return send({ items: [area], next_cursor: null });
    if (path === "/api/registry") {
      const agent = {
        id: "researcher",
        version: "1.0.0",
        kind: "agent",
        name: { en: "Researcher" },
        config: {
          ...minimalAgentConfig(),
          remove_default: ["workspace_message"],
        },
      };
      if (new URL(request.url()).searchParams.get("kind") === "agent")
        return send([
          agent,
          { ...agent, id: "aidash.tenant-configurator" },
          {
            ...agent,
            id: "installed",
            installation: {
              contract: 1,
              tenant: "acme",
              installation: "package-one",
              revision: 1,
            },
          },
        ]);
      return send([
        agent,
        {
          id: "skill-source",
          version: "1.0.0",
          kind: "source",
          name: { en: "Reviewed Skills" },
          config: { source: { adapter: "skill_roots" } },
        },
        {
          id: "conversation-memory",
          version: "1.0.0",
          kind: "memory",
          name: { en: "Conversation memory" },
          config: {},
        },
        {
          id: "approved-shell",
          version: "1.0.0",
          kind: "bundle",
          name: { en: "Approved Shell package" },
          config: {},
        },
      ]);
    }
    if (path === "/api/references")
      return send({
        items: [
          {
            reference_id: "ref-one",
            revision: 1,
            name: "broken.pdf",
            state: "ready",
            extraction_state: "malformed",
            digest: "b".repeat(64),
          },
        ],
        next_cursor: null,
      });
    if (path.endsWith("/session") && path !== "/api/session")
      return send({
        active_run_id: "run-0",
        last_run_id: "run-0",
        last_agent_version: "1.0.0",
      });
    if (path.endsWith("/core-operations"))
      return send({ items: [], next_cursor: null });
    if (path === "/api/capabilities/approvals")
      return send({ items: approvals, next_cursor: null });
    if (
      request.method() === "POST" &&
      (path.startsWith("/api/execution-scopes/") ||
        path.startsWith("/api/executions/") ||
        path.startsWith("/api/capabilities/") ||
        /^\/api\/threads\/[^/]+\/(?:scratch\/clear|agents\/[^/]+\/executions)$/.test(
          path,
        ) ||
        path.endsWith("/delete") ||
        path.includes("/capability-configuration"))
    ) {
      calls.push({ path, body });
      // A deleted Thread leaves the State, as the server tombstones it.
      const deleted = /^\/api\/threads\/([^/]+)\/delete$/.exec(path)?.[1];
      if (deleted) {
        fixture.deleteThread(deleted);
        return send({
          thread_id: deleted,
          state: "deleted",
        });
      }
      if (path.endsWith("/python")) {
        pythonCalls++;
        return send(
          pythonCalls === 1
            ? {
                status: "blocked",
                session_reset: true,
                session_id: "new-session",
                reset_reason: "idle_timeout",
                error: { code: "SESSION_RESET", message: "Acknowledge reset" },
              }
            : {
                status: "prepared",
                session_id: "new-session",
                operation_id: "python-one",
              },
        );
      }
      if (path.endsWith("/skills/list"))
        return send({
          skills: [
            {
              skill_id: "direct-one",
              name: "Analyze",
              description: "Read the CSV",
              origin: "upload:analysis/SKILL.md",
            },
          ],
          next_cursor: null,
        });
      if (path.endsWith("/skills/load"))
        return send({
          path: "SKILL.md",
          content: "Analyze the selected CSV.",
          files: [{ path: "scripts/check.py", size: 24 }],
        });
      if (path.endsWith("/skills/read"))
        return send({
          path: "scripts/check.py",
          content: "print('must not execute')",
        });
      if (path.endsWith("/decide"))
        approvals[0].state = String(
          body.choice === "deny" ? "denied" : "approved",
        );
      return send({ status: "completed", accepted_run_id: "run-0" });
    }
    return route.fallback();
  });
  return { ...fixture, calls };
}

async function openAgentSettings(page: Page) {
  await core(page);
  await page.route("**/api/registry/*/*/secret-readiness", (route) =>
    route.fulfill({ json: [] }),
  );
  await page.route("**/api/registry?kind=agent", (route) =>
    route.fulfill({
      json: ["alpha", "beta", "deferred"].map((id) => ({
        id,
        version: "1.0.0",
        kind: "agent",
        name: { en: id },
        config: {
          ...minimalAgentConfig(),
          ...(id === "deferred" ? { exposure: { version: "deferred@1" } } : {}),
        },
      })),
    }),
  );
  await page.goto("/settings?view=agents");
  const panel = page.locator("details").filter({
    has: page.locator("summary", {
      hasText: "Agent capabilities, Skills and original references",
    }),
  });
  await panel.locator("summary").click();
  return panel;
}

test("Agent capability retries reuse keys only for the same Agent", async ({
  page,
}) => {
  const panel = await openAgentSettings(page);
  const calls: { path: string; key: string }[] = [];
  await page.route("**/api/agents/*/capabilities", (route) => {
    const request = route.request();
    calls.push({
      path: new URL(request.url()).pathname,
      key: request.postDataJSON().idempotency_key,
    });
    if (calls.length === 1) return route.abort("failed");
    return route.fulfill({ json: { catalog_approval_required: true } });
  });
  const source = panel.getByLabel("Source Agent version");
  const save = panel.getByRole("button", { name: "Save a new version" });
  await source.selectOption("alpha@1.0.0");
  await save.click();
  await expect(panel.getByRole("alert")).toBeVisible();
  await save.click();
  await expect(panel.getByRole("status")).toContainText("Saved 1.0.1");
  await source.selectOption("beta@1.0.0");
  await save.click();
  await expect(panel.getByRole("status")).toContainText("Saved 1.0.1");
  expect(calls.map((c) => c.path)).toEqual([
    "/api/agents/alpha/capabilities",
    "/api/agents/alpha/capabilities",
    "/api/agents/beta/capabilities",
  ]);
  expect(calls[0].key).toBeTruthy();
  expect(calls[1].key).toBe(calls[0].key);
  expect(calls[2].key).toBeTruthy();
  expect(calls[2].key).not.toBe(calls[0].key);
});

test("Agent settings follow the pinned Skill exposure policy", async ({
  page,
}) => {
  const panel = await openAgentSettings(page);
  const source = panel.getByLabel("Source Agent version");
  const tool = (name: string) =>
    panel.getByRole("checkbox", { name, exact: true });
  await source.selectOption("alpha@1.0.0");
  await expect(tool("skill_list")).toBeEnabled();
  await expect(tool("skill_asset_read")).toHaveCount(0);
  await source.selectOption("deferred@1.0.0");
  for (const name of ["skill_list", "skill_load", "skill_read"])
    await expect(tool(name)).toHaveCount(0);
  const asset = tool("skill_asset_read");
  await asset.uncheck();
  const saved: Record<string, unknown>[] = [];
  await page.route("**/api/agents/deferred/capabilities", (route) => {
    saved.push(route.request().postDataJSON());
    return route.fulfill({ json: { catalog_approval_required: true } });
  });
  const save = panel.getByRole("button", { name: "Save a new version" });
  await save.click();
  await expect(panel.getByRole("status")).toContainText("Saved 1.0.1");
  expect(saved[0].remove_default).toEqual(["skill_asset_read"]);
  expect(saved[0]).not.toHaveProperty("exposure");
  await panel
    .getByLabel("Item to add")
    .selectOption("source:skill-source@1.0.0");
  await panel
    .getByRole("button", { name: "Add to this Agent", exact: true })
    .click();
  await expect(asset).toBeChecked();
  await expect(asset).toBeDisabled();
  await panel.getByLabel("New immutable version").fill("1.0.2");
  await save.click();
  await expect(panel.getByRole("status")).toContainText("Saved 1.0.2");
  expect(saved[1].remove_default).toEqual([]);
});

test("Binding setup saves explicit Sources and Host packages in a new immutable version", async ({
  page,
}, info) => {
  const { errors } = await core(page);
  let saved: Record<string, unknown> | undefined;
  await page.route("**/api/agents/researcher/capabilities", (route) => {
    saved = route.request().postDataJSON();
    return route.fulfill({ json: { catalog_approval_required: true } });
  });
  await page.goto("/settings?view=agents");
  const config = page.locator("details", {
    has: page.locator("summary", {
      hasText: "Agent capabilities, Skills and original references",
    }),
  });
  await config.locator("summary").click();
  const source = config.getByLabel("Source Agent version");
  await expect(source.locator("option")).toHaveText([
    "Select an Agent",
    "Researcher · 1.0.0",
  ]);
  await source.selectOption("researcher@1.0.0");
  await expect(config.getByLabel("Registering Node")).toHaveValue(
    "aidash://home",
  );
  await expect(config.getByLabel("Registering Node")).not.toBeEditable();
  await expect(
    config.getByText("thread_read and human_request are always included.", {
      exact: false,
    }),
  ).toBeVisible();
  await expect(
    config.getByRole("checkbox", { name: "thread_read", exact: true }),
  ).toHaveCount(0);
  await expect(
    config.getByRole("checkbox", { name: "human_request", exact: true }),
  ).toHaveCount(0);
  for (const operation of ["memory_lookup", "memory_edit"]) {
    await expect(
      config.getByRole("checkbox", { name: operation, exact: true }),
    ).toBeVisible();
  }
  // Memory is built in (#1022), so the picker offers no memory definition.
  await expect(
    config
      .getByLabel("Item to add")
      .locator('option[value="memory:conversation-memory@1.0.0"]'),
  ).toHaveCount(0);
  await expect(
    config.getByText("bundle: aidash://home/approved-shell@1.0.0", {
      exact: true,
    }),
  ).toHaveCount(0);
  for (const target of [
    "source:skill-source@1.0.0",
    "bundle:approved-shell@1.0.0",
  ]) {
    await config.getByLabel("Item to add").selectOption(target);
    await config
      .getByRole("button", { name: "Add to this Agent", exact: true })
      .click();
  }
  await config
    .getByLabel("Member IDs (empty selects all)")
    .fill("shell_exec, shell_poll, shell_cancel");
  // Saved before the Workspace tools became Thread tools (#1008).
  await expect(
    config.getByRole("checkbox", { name: "thread_message", exact: true }),
  ).not.toBeChecked();
  await config
    .getByRole("checkbox", { name: "task_delegate", exact: true })
    .uncheck();
  await config.getByLabel("New immutable version").fill("1.1.0");
  await config
    .getByRole("button", { name: "Save a new version", exact: true })
    .click();
  await expect(config.getByRole("status")).toHaveText(
    "Saved 1.1.0. It becomes available after catalog approval.",
  );
  expect(saved).toMatchObject({
    source_version: "1.0.0",
    new_version: "1.1.0",
    remove_default: ["thread_message", "task_delegate"],
    bindings: [
      {
        kind: "source",
        target: {
          registry_deployment: "aidash://home",
          id: "skill-source",
          version: "1.0.0",
        },
        narrow: {},
      },
      {
        kind: "bundle",
        target: {
          registry_deployment: "aidash://home",
          id: "approved-shell",
          version: "1.0.0",
        },
        narrow: {},
        members: ["shell_exec", "shell_poll", "shell_cancel"],
      },
    ],
  });
  expect(Object.keys(saved ?? {}).sort()).toEqual([
    "bindings",
    "idempotency_key",
    "new_version",
    "remove_default",
    "source_version",
  ]);
  await config
    .getByRole("button", { name: "Remove from this Agent", exact: true })
    .nth(0)
    .click();
  await config.getByLabel("New immutable version").fill("1.2.0");
  await config
    .getByRole("button", { name: "Save a new version", exact: true })
    .click();
  await expect(config.getByRole("status")).toHaveText(
    "Saved 1.2.0. It becomes available after catalog approval.",
  );
  expect(saved?.bindings).toHaveLength(1);
  await page.screenshot({
    path: info.outputPath("binding-setup.png"),
    fullPage: true,
  });
  expect(errors).toEqual([]);
});

test("failed-extraction originals stay private and downloadable", async ({
  page,
}) => {
  const { errors } = await core(page);
  const writes: { method: string; path: string; body: unknown }[] = [];
  let uploaded = false;
  // The Runner lost the first extraction, so the second attempt is shown first.
  let lost = true;
  const upload = "11111111-1111-4111-8111-111111111111";
  // The file goes in resumable parts (tus 1.0, ADR 0168).
  await page.route("**/api/uploads**", (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    writes.push({
      method: request.method(),
      path,
      body:
        request.method() === "PATCH"
          ? request.postDataBuffer()?.toString()
          : request.headers()["upload-length"],
    });
    if (request.method() === "POST")
      return route.fulfill({
        status: 201,
        headers: {
          "Tus-Resumable": "1.0.0",
          Location: `/api/uploads/${upload}`,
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
  await page.route("**/api/references**", (route) => {
    const path = new URL(route.request().url()).pathname;
    if (route.request().method() === "POST") {
      writes.push({
        method: "POST",
        path,
        body: route.request().postDataJSON(),
      });
      uploaded = true;
      const reference = {
        reference_id: "uploaded-original",
        state: "extracting",
        digest: "b".repeat(64),
      };
      return route.fulfill({
        json: {
          reference,
          reused: false,
          attachment: { ...reference, path: "broken.pdf" },
        },
      });
    }
    return route.fulfill({
      json: {
        items: uploaded
          ? [
              {
                reference_id: "uploaded-original",
                revision: 2,
                name: "broken.pdf",
                ...(lost
                  ? {
                      state: "extracting",
                      extraction_state: "runtime_lost",
                      extraction_attempt: 2,
                    }
                  : { state: "ready", extraction_state: "malformed" }),
                digest: "b".repeat(64),
              },
            ]
          : [],
        next_cursor: null,
      },
    });
  });
  await page.goto("/settings?view=agents");
  await page
    .getByLabel("Add PDF, Word, PowerPoint, Excel or text")
    .setInputFiles({
      name: "broken.pdf",
      mimeType: "application/pdf",
      buffer: Buffer.from("%PDF-broken"),
    });
  await expect(
    page.getByText("Reading the document again (2/3)", { exact: true }),
  ).toBeVisible();
  lost = false;
  await expect(
    page.getByText("ready · malformed", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Download original", exact: true }),
  ).toBeEnabled();
  expect(writes).toEqual([
    { method: "POST", path: "/api/uploads", body: "11" },
    { method: "PATCH", path: `/api/uploads/${upload}`, body: "%PDF-broken" },
    // An empty PATCH at the end waits until the server assembled the file.
    { method: "PATCH", path: `/api/uploads/${upload}`, body: undefined },
    { method: "POST", path: "/api/references", body: { upload_id: upload } },
  ]);
  expect(errors).toEqual([]);
});

test("a capacity refusal ends the upload before a new status or data request", async ({
  page,
}) => {
  await core(page);
  const methods: string[] = [];
  const upload = "11111111-1111-4111-8111-111111111111";
  await page.route("**/api/uploads**", (route) => {
    const method = route.request().method();
    methods.push(method);
    if (method === "POST")
      return route.fulfill({
        status: 201,
        headers: {
          "Tus-Resumable": "1.0.0",
          Location: `/api/uploads/${upload}`,
          "Upload-Offset": "0",
        },
      });
    if (method === "HEAD")
      return route.fulfill({
        status: 200,
        headers: {
          "Tus-Resumable": "1.0.0",
          "Upload-Offset": "0",
          "Upload-Length": "7",
        },
      });
    return route.fulfill({
      status: 409,
      headers: { "Tus-Resumable": "1.0.0" },
      json: { error: "object_storage_full: Deployment limit reached" },
    });
  });
  await page.goto("/settings?view=agents");
  await page
    .getByLabel("Add PDF, Word, PowerPoint, Excel or text")
    .setInputFiles({
      name: "sample.txt",
      mimeType: "text/plain",
      buffer: Buffer.from("example"),
    });
  await expect(page.getByText(/object_storage_full/)).toBeVisible();
  expect(methods).toEqual(["POST", "PATCH"]);
});

/** Opens the Agent work of the Thread `thread-one`, which #1008 moved from
 *  the reply-thread pane to the Thread's Results tab. */
async function openThread(page: Page) {
  await page.goto("/collaboration?channel=thread-one");
  await page.getByRole("tab", { name: /^Results/ }).click();
  await expect(page.getByRole("heading", { name: "Agent work" })).toBeVisible();
}

for (const role of ["member", "administrator"] as const) {
  test(`Thread offers a minimal Agent and respects Configurator access for the ${role}`, async ({
    page,
  }) => {
    await core(page, {
      coreCapabilities: false,
      coreVersion: false,
      configuratorRole: role,
    });
    await openThread(page);
    const agents = page.getByLabel("Agent to run");
    await expect(agents.locator("option")).toHaveText([
      "Choose",
      "researcher@1.0.0",
      ...(role === "administrator" ? ["aidash.tenant-configurator@0.1.0"] : []),
    ]);
    await expect(agents).toHaveValue("researcher@1.0.0");
  });
}

test("Live preview background status is quiet when absent or unavailable", async ({
  page,
}) => {
  const { errors } = await core(page);
  let status = 404;
  let requests = 0;
  await page.route("**/api/executions/run-0/live-preview", (route) => {
    requests++;
    return route.fulfill({
      status,
      json: { error: status === 404 ? "not_found" : "unavailable" },
    });
  });
  await openThread(page);
  await expect.poll(() => requests).toBeGreaterThan(0);
  await expect(page.getByText("Live preview", { exact: true })).toHaveCount(0);

  status = 503;
  await expect(
    page.getByText("Live preview status is temporarily unavailable. Retrying."),
  ).toBeVisible();
  await expect(page.getByRole("alert")).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("starting work, steering and stopping remain usable; stale Python requires explicit acknowledgement", async ({
  page,
}, info) => {
  const { calls, errors } = await core(page);
  await openThread(page);
  await expect(page.getByLabel("Agent to run")).toHaveValue("researcher@1.0.0");
  await page.getByLabel("Agent to run").selectOption("researcher@1.1.0");
  await page.getByLabel("Next instruction").fill("Check the next result");
  await page.getByRole("button", { name: "Start work" }).click();
  await expect
    .poll(
      () =>
        calls.filter((c) => c.path.includes("/agents/researcher/executions"))
          .length,
    )
    .toBe(1);
  expect(
    calls.find((c) => c.path.includes("/agents/researcher/executions"))?.body
      .agent_version,
  ).toBe("1.1.0");
  await page.getByLabel("Next instruction").fill("Use the corrected value");
  await page.getByRole("button", { name: "Steer active Run" }).click();
  await expect
    .poll(
      () => calls.find((c) => c.path.endsWith("/steer"))?.body.expected_run_id,
    )
    .toBe("run-0");
  await page.getByRole("button", { name: "Stop Run", exact: true }).click();
  await page.locator("summary", { hasText: "Shell · Python" }).click();
  await page
    .getByRole("textbox", { name: "Code", exact: true })
    .fill("print(counter)");
  await page.getByRole("button", { name: "Execute", exact: true }).click();
  await expect(
    page.getByText("Python memory was reset.", { exact: false }),
  ).toBeVisible();
  expect(calls.filter((c) => c.path.endsWith("/python"))).toHaveLength(1);
  await page.screenshot({
    path: info.outputPath("python-reset.png"),
    fullPage: true,
  });
  const acknowledge = page.getByRole("button", {
    name: "Acknowledge reset and execute this code",
  });
  await acknowledge.focus();
  await page.keyboard.press("Enter");
  await expect
    .poll(() => calls.filter((c) => c.path.endsWith("/python")).length)
    .toBe(2);
  expect(
    calls.filter((c) => c.path.endsWith("/python"))[1].body.expected_session_id,
  ).toBe("new-session");
  expect(errors).toEqual([]);
});

test("progressive Skills and denied approval show actionable state", async ({
  page,
}, info) => {
  const { calls, errors } = await core(page);
  await openThread(page);
  await page.locator("summary", { hasText: /^Skills$/ }).click();
  await page.getByRole("button", { name: "List available Skills" }).click();
  await expect(
    page.getByText("upload:analysis/SKILL.md", { exact: false }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Load instructions" }).click();
  await page.getByRole("button", { name: "scripts/check.py" }).click();
  await expect(
    page.getByText("print('must not execute')", { exact: true }),
  ).toBeVisible();
  // A pinned Skill is selected by its ID alone; the panel never sends a digest (#1844).
  expect(
    calls
      .filter((c) => /\/skills\/(load|read)$/.test(c.path))
      .map((c) => c.body.skill_id),
  ).toEqual(["direct-one", "direct-one"]);
  expect(
    calls.filter(
      (c) =>
        /\/skills\/(load|read)$/.test(c.path) &&
        ("digest" in c.body || "expected_digest" in c.body),
    ),
  ).toHaveLength(0);
  expect(calls.filter((c) => /\/(shell|python)$/.test(c.path))).toHaveLength(0);
  await expect(
    page.getByText("Blocked: no eligible approver", { exact: false }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Allow once", exact: true }),
  ).toHaveCount(1);
  await page.getByRole("button", { name: "Deny", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Allow once", exact: true }),
  ).toHaveCount(0);
  await page.screenshot({
    path: info.outputPath("scoped-thread.png"),
    fullPage: true,
  });
  expect(errors).toEqual([]);
});

const toolArguments = { account: "acme", fields: ["owner", "stage"] };

function toolApproval(id: string, patch: Record<string, unknown> = {}) {
  return {
    id,
    area_id: "area-one",
    run_id: "run-0",
    revision: 1,
    kind: "tool_call",
    state: "pending",
    requester: "alice",
    viewer_is_approver: true,
    viewer_can_decide_inline: true,
    targets: ["tool:crm@1.0.0#invoke"],
    action: "tool.call_unapproved",
    expires_at: "2099-01-01T00:00:00Z",
    agent_id: "researcher",
    agent_version: "1.0.0",
    tool: "crm",
    version: "1.0.0",
    operation: "invoke",
    call: { id: "call-0", name: "lookup_account", arguments: toolArguments },
    ...patch,
  };
}

test("a Tool call approval shows the exact call and is allowed once, for this Run or denied", async ({
  page,
}) => {
  const { calls, errors } = await core(page);
  const longArguments = Object.fromEntries(
    Array.from({ length: 80 }, (_, i) => [`field_${i}`, `value ${i}`]),
  );
  const cards = [
    toolApproval("team-approval", {
      tool: "aidash.topology_apply",
      operation: "topology_apply",
      call: {
        id: "team-call",
        name: "topology_apply",
        arguments: {
          document: JSON.stringify({
            participants: [
              {
                id: "review",
                agent: "reviewer@1",
                why: "Expertise",
              },
            ],
            threads: [],
            entry_points: ["review"],
            exit_points: ["review"],
            why_entry_exit: "standard",
          }),
        },
      },
    }),
    toolApproval("tool-once"),
    toolApproval("tool-run", {
      call: { id: "call-1", name: "lookup_account", arguments: { id: "run" } },
    }),
    toolApproval("tool-deny", {
      call: { id: "call-2", name: "lookup_account", arguments: { id: "deny" } },
    }),
    toolApproval("tool-long", {
      call: { id: "call-3", name: "export", arguments: longArguments },
    }),
    toolApproval("tool-denied", {
      state: "denied",
      decided_by: "bob",
      decided_at: "2026-10-19T00:00:00Z",
      call: { id: "call-4", name: "lookup_account", arguments: { id: "no" } },
    }),
    toolApproval("tool-blocked", {
      state: "blocked",
      viewer_is_approver: false,
      call: { id: "call-5", name: "lookup_account", arguments: { id: "nb" } },
    }),
    {
      ...toolApproval("tool-grant", {
        kind: "grant",
        state: "active",
        call: null,
        decided_by: "alice",
      }),
      revision: 3,
    },
  ];
  await page.route("**/api/capabilities/approvals**", (route) => {
    const url = new URL(route.request().url());
    if (
      route.request().method() !== "GET" ||
      url.pathname !== "/api/capabilities/approvals"
    )
      return route.fallback();
    return route.fulfill({ json: { items: cards, next_cursor: null } });
  });
  await openThread(page);
  const inline = page.getByRole("region", {
    name: "Approvals for this Thread",
  });

  await expect(
    inline.getByRole("list", { name: "Participant lanes" }),
  ).toContainText("review");
  const once = inline
    .getByRole("article", { name: "Tool call approval" })
    .filter({
      has: page
        .getByRole("region", { name: /^Arguments/ })
        .filter({ hasText: JSON.stringify(toolArguments, null, 2) }),
    });
  for (const text of ["crm@1.0.0", "researcher@1.0.0", "lookup_account"])
    await expect(once.getByText(text, { exact: true })).toBeVisible();
  await expect(
    once
      .getByRole("term")
      .filter({ hasText: /^Operation$/ })
      .locator("+ dd"),
  ).toHaveText("invoke");
  const shown = once.getByRole("region", { name: /^Arguments/ });
  await expect(shown).toHaveText(JSON.stringify(toolArguments, null, 2));
  await expect(
    once.getByText("once allowed, this exact call runs", { exact: false }),
  ).toBeVisible();

  // A long argument list stays in a bounded block that scrolls.
  const long = inline
    .getByRole("article", { name: "Tool call approval" })
    .filter({ hasText: "export" })
    .getByRole("region", { name: /^Arguments/ });
  const box = await long.evaluate((el) => ({
    scrolls: el.scrollHeight > el.clientHeight,
    height: el.clientHeight,
    overflow: getComputedStyle(el).overflowY,
  }));
  expect(box).toMatchObject({ scrolls: true, overflow: "auto" });
  expect(box.height).toBeLessThanOrEqual(220);

  await once.getByRole("button", { name: "Allow once", exact: true }).click();
  await expect
    .poll(() => calls.find((c) => c.path.endsWith("/tool-once/decide"))?.body)
    .toMatchObject({
      choice: "allow_once",
      expected_revision: 1,
      targets: null,
      expires_at: null,
    });

  const run = inline
    .getByRole("article", { name: "Tool call approval" })
    .filter({ hasText: '"id": "run"' });
  await run.getByRole("checkbox").check();
  await expect(
    run.getByText(
      "Every later invoke call of crm@1.0.0 in this Run, whatever its arguments, until expiry. New user input does not end it",
      { exact: false },
    ),
  ).toBeVisible();
  await run.getByLabel("Duration (minutes, up to 60)").fill("30");
  await run.getByRole("button", { name: "Allow for this Run" }).click();
  await expect
    .poll(() => calls.find((c) => c.path.endsWith("/tool-run/decide"))?.body)
    .toMatchObject({
      choice: "allow_run",
      targets: ["tool:crm@1.0.0#invoke"],
    });
  const granted = calls.find((c) => c.path.endsWith("/tool-run/decide"))!;
  const minutes =
    (Date.parse(String(granted.body.expires_at)) - Date.now()) / 60000;
  expect(minutes).toBeGreaterThan(29);
  expect(minutes).toBeLessThanOrEqual(30);

  await inline
    .getByRole("article", { name: "Tool call approval" })
    .filter({ hasText: '"id": "deny"' })
    .getByRole("button", { name: "Deny", exact: true })
    .click();
  await expect
    .poll(() => calls.find((c) => c.path.endsWith("/tool-deny/decide"))?.body)
    .toMatchObject({ choice: "deny", targets: null, expires_at: null });

  // Decided and blocked approvals say the call is refused and the Run goes on.
  await expect(
    page.getByText(
      /^Denied by bob at .+\. The call is refused and the Run continues\.$/,
    ),
  ).toBeVisible();
  await expect(
    page.getByText(
      "Nobody in this Tenant may approve calls of crm@1.0.0. The call is refused and the Run continues.",
      { exact: true },
    ),
  ).toBeVisible();
  const grant = page.getByRole("article", { name: "Tool Run grant" });
  await expect(
    grant.getByText("Every later invoke call of crm@1.0.0", { exact: false }),
  ).toBeVisible();
  await grant.getByRole("button", { name: "Revoke" }).click();
  await expect
    .poll(
      () =>
        calls.find(
          (c) => c.path === "/api/capabilities/grants/tool-grant/revoke",
        )?.body,
    )
    .toMatchObject({ expected_revision: 3 });

  // The approver's inbox lists the same pending approvals and the grant given.
  await page.getByRole("button", { name: /Decisions/ }).click();
  const inbox = page.getByRole("region", {
    name: "Approvals awaiting you",
    exact: true,
  });
  await expect(
    inbox.getByRole("article", { name: "Tool call approval" }),
  ).toHaveCount(5);
  await expect(
    page
      .getByRole("region", { name: "Run grants you gave", exact: true })
      .getByRole("article", { name: "Tool Run grant" }),
  ).toHaveCount(1);
  expect(errors).toEqual([]);
});

test("clearing and deleting a Thread uses its Scratch folder workflow", async ({
  page,
}) => {
  const { calls, errors } = await core(page);
  await openThread(page);
  await page.locator("summary", { hasText: "Manage Thread" }).click();

  page.once("dialog", (dialog) => dialog.dismiss());
  await page
    .getByRole("button", { name: "Clear Scratch folder", exact: true })
    .click();
  expect(
    calls.filter((call) => call.path.endsWith("/scratch/clear")),
  ).toHaveLength(0);

  page.once("dialog", (dialog) => dialog.accept());
  await page
    .getByRole("button", { name: "Clear Scratch folder", exact: true })
    .click();
  await expect
    .poll(() =>
      calls.some(
        (call) => call.path === "/api/threads/thread-one/scratch/clear",
      ),
    )
    .toBe(true);

  page.once("dialog", (dialog) => dialog.accept());
  await page
    .getByRole("button", { name: "Delete Thread", exact: true })
    .click();
  await expect
    .poll(
      () =>
        calls.find((call) => call.path === "/api/threads/thread-one/delete")
          ?.body,
    )
    .toEqual({
      idempotency_key: expect.any(String),
    });
  expect(errors).toEqual([]);
});

test("thread run retries reuse an ambiguous idempotency key and changed prompts get a new key", async ({
  page,
}) => {
  const { errors } = await core(page);
  const requests: Record<string, unknown>[] = [];
  await page.route("**/api/execution-scopes*", (route) =>
    route.fulfill({ json: { items: [], next_cursor: null } }),
  );
  // An Agent runs in the Thread itself (#1008).
  await page.route("**/api/threads/*/agents/*/executions", async (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    requests.push(route.request().postDataJSON());
    if (requests.length === 1) return route.abort("failed");
    return route.fulfill({ json: { id: "new-area" } });
  });
  await openThread(page);
  await page.getByLabel("Agent to run").selectOption("researcher@1.0.0");
  const prompt = page.getByLabel("Next instruction");
  const start = page.getByRole("button", { name: "Start work", exact: true });
  await prompt.fill("First instruction");
  await start.click();
  await expect(page.getByRole("alert")).toBeVisible();
  await start.click();
  await expect.poll(() => requests.length).toBe(2);
  await prompt.fill("Changed instruction");
  await expect(start).toBeEnabled();
  await start.click();
  await expect.poll(() => requests.length).toBe(3);
  expect(requests[0].idempotency_key).toBe(requests[1].idempotency_key);
  expect(requests[2].idempotency_key).not.toBe(requests[1].idempotency_key);
  expect(errors).toEqual([]);
});

test("a Thread registers a chosen Task Model, approves it and retries the same start", async ({
  page,
}) => {
  await setup(page, {
    subject: true,
    coreCapabilities: true,
    taskModelAgent: true,
  });
  const reference = { id: "registered-gpt", version: "1.0.0" };
  let approved = false;
  const starts: Record<string, unknown>[] = [];
  const registrations: Record<string, unknown>[] = [];
  await page.route("**/api/working-areas*", (route) =>
    route.fulfill({ json: { items: [], next_cursor: null } }),
  );
  await page.route("**/api/providers/openrouter/models", (route) =>
    route.fulfill({
      json: {
        models: [
          {
            id: "openai/gpt-6.2-sol",
            name: "GPT Sol",
            supported_parameters: ["reasoning_effort"],
            reasoning: {
              supported_efforts: ["max", "xhigh", "high", "medium", "low"],
            },
            context_length: 16000,
            top_provider: { max_completion_tokens: 1000 },
            pricing: { prompt: "0.000001", completion: "0.000002" },
            architecture: {
              input_modalities: ["text"],
              output_modalities: ["text"],
            },
          },
        ],
      },
    }),
  );
  await page.route("**/api/registry", (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    registrations.push(route.request().postDataJSON().config);
    return route.fulfill({ json: reference });
  });
  await page.route("**/api/threads/*/agents/*/executions", (route) => {
    starts.push(route.request().postDataJSON());
    return approved
      ? route.fulfill({ json: {} })
      : route.fulfill({
          status: 409,
          json: {
            code: "task_model_not_approved",
            model: reference,
            can_approve: true,
          },
        });
  });
  await page.route("**/catalog/review**", (route) => {
    if (route.request().method() === "POST") {
      expect(route.request().postDataJSON().items[0]).toMatchObject({
        reference,
        scope: "deployment",
      });
      approved = true;
      return route.fulfill({ json: {} });
    }
    return route.fulfill({
      json: {
        root: reference,
        node: "home",
        hidden: 0,
        closure_digest: "digest",
        ready: approved,
        items: [
          {
            reference,
            kind: "model",
            name: { en: "GPT Sol" },
            description: { en: "Model" },
            consumers: [],
            digest: "model-digest",
            status: approved ? "approved" : "approvable",
            approved,
            can_approve: true,
            expected_revision: 0,
            widen: false,
            restriction: null,
            proposed_restriction: null,
          },
        ],
      },
    });
  });
  await openThread(page);
  await page.getByLabel("Agent to run").selectOption("researcher@1.0.0");
  const start = page.getByRole("button", { name: "Start work", exact: true });
  await page.getByLabel("Next instruction").fill("Investigate this request");
  await expect(start).toBeDisabled();
  await page.getByRole("combobox", { name: /model ID/i }).fill("GPT Sol");
  await page
    .getByRole("option", { name: /GPT Sol/ })
    .first()
    .click();
  await expect(page.getByRole("slider")).toHaveAttribute(
    "aria-valuetext",
    "medium",
  );
  await page.getByRole("slider").press("End");
  await start.click();
  const review = page.getByRole("dialog");
  await expect(
    review.getByLabel("Approval scope").locator("option"),
  ).toHaveCount(1);
  await review.getByRole("button", { name: /Approve selected/ }).click();
  await expect.poll(() => starts.length).toBe(2);
  expect(starts[0]).toMatchObject({
    task_model: { model: reference, reasoning_effort: "max" },
  });
  expect(starts[1]).toEqual(starts[0]);
  expect(registrations).toHaveLength(1);
  expect(registrations[0]).toMatchObject({
    provider_credential: "openrouter",
    model_id: "openai/gpt-6.2-sol",
  });
  await expect(review).toHaveCount(0);
});

test("steering retries reuse an ambiguous key and changed prompts get a new key", async ({
  page,
}) => {
  const { errors } = await core(page);
  const requests: Record<string, unknown>[] = [];
  await page.route("**/api/execution-scopes/area-one/steer", async (route) => {
    requests.push(route.request().postDataJSON());
    if (requests.length === 1) return route.abort("failed");
    return route.fulfill({ json: { status: "queued" } });
  });
  await openThread(page);
  const prompt = page.getByLabel("Next instruction");
  const steer = page.getByRole("button", {
    name: "Steer active Run",
    exact: true,
  });
  await prompt.fill("Keep the original request");
  await steer.click();
  await expect(page.getByRole("alert")).toBeVisible();
  await steer.click();
  await expect.poll(() => requests.length).toBe(2);
  await prompt.fill("Use a changed request");
  await steer.click();
  await expect.poll(() => requests.length).toBe(3);
  expect(requests[0].expected_run_id).toBe("run-0");
  expect(requests[0].idempotency_key).toBe(requests[1].idempotency_key);
  expect(requests[2].idempotency_key).not.toBe(requests[1].idempotency_key);
  expect(errors).toEqual([]);
});

test("a generated image uses its Run and command download endpoint", async ({
  page,
}) => {
  const { createHash } = await import("node:crypto");
  const { errors } = await core(page);
  const imageData =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=";
  const bytes = Buffer.from(imageData, "base64");
  const file = {
    file_id: "display-one",
    path: "plot.png",
    digest: createHash("sha256").update(bytes).digest("hex"),
    size: bytes.length,
    media_type: "image/png",
    scope: "working",
  };
  const downloads: string[] = [];
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path.endsWith("/python/poll"))
      return route.fulfill({
        json: {
          operation_id: "display-operation",
          area_id: "area-one",
          kind: "code_interpreter",
          status: "completed",
          displays: [file],
        },
      });
    if (path.endsWith("/core-operations"))
      return route.fulfill({
        json: {
          items: [
            {
              operation_id: "display-operation",
              area_id: "area-one",
              kind: "code_interpreter",
              status: "completed",
              displays: [file],
            },
          ],
          next_cursor: null,
        },
      });
    if (path.endsWith("/files/display-one/download")) {
      downloads.push(path);
      return route.fulfill({
        json: {
          file,
          data: imageData,
          next_offset: null,
        },
      });
    }
    return route.fallback();
  });
  await openThread(page);
  await page.locator("summary", { hasText: "Shell · Python" }).click();
  await page.getByRole("button", { name: "Show image", exact: true }).click();
  const image = page.getByRole("img", { name: "Graph generated by Python" });
  await expect(image).toBeVisible();
  await expect
    .poll(() =>
      image.evaluate((element) => (element as HTMLImageElement).naturalWidth),
    )
    .toBe(1);
  const imageDownload = page.waitForEvent("download");
  await page
    .getByRole("button", { name: "Download output", exact: true })
    .click();
  expect((await imageDownload).suggestedFilename()).toBe("plot.png");
  expect(downloads).toEqual([
    "/api/executions/run-0/core-operations/display-operation/files/display-one/download",
    "/api/executions/run-0/core-operations/display-operation/files/display-one/download",
  ]);
  expect(errors).toEqual([]);
});

test("an App API approval link opens the eligible approver's queue at the requested card", async ({
  page,
}) => {
  const { errors } = await core(page);
  await page.route("**/api/capabilities/approvals**", (route) =>
    route.fulfill({
      json: {
        items: [
          toolApproval("another"),
          toolApproval("requested", {
            call: {
              id: "call-1",
              name: "lookup_account",
              arguments: { id: "linked approval" },
            },
          }),
        ],
        next_cursor: null,
      },
    }),
  );
  await page.goto("/trust?approval=requested");
  const queue = page.getByRole("region", { name: "Approvals awaiting you" });
  await expect(queue.getByRole("article").first()).toContainText(
    "linked approval",
  );
  await page.keyboard.press("Escape");
  await expect(queue).toBeHidden();
  await page.goto("/trust?approval=not-eligible");
  await expect(page.getByRole("button", { name: /Decisions/ })).toBeVisible();
  await expect(queue).toBeHidden();
  expect(errors).toEqual([]);
});
