/** The one list of everything that the Agents of a Tenant can use. */
import type { Page } from "@playwright/test";
import {
  agent,
  agentId,
  connection,
  connectionId,
  member,
  model,
  personalTenant,
  plugin,
  profile,
  script,
  sharedId,
  sharedTenant,
  skill,
  uuid,
} from "../workspace-data.ts";
import { expect, sentTo, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";

const at = (kind?: string, tenant: string = sharedTenant) =>
  `/t/${tenant}/registry${kind ? `?kind=${kind}` : ""}`;
const row = (page: Page, name: string) =>
  page.getByRole("article").filter({
    has: page.getByRole("heading", { name, exact: true }),
  });
/** Opens a row and returns it. */
const opened = async (page: Page, name: string) => {
  await row(page, name).getByRole("button", { name, exact: true }).click();
  return row(page, name);
};
const dialog = (page: Page, name: string) => page.getByRole("dialog", { name });
const anthropic = connection({
  id: uuid(42),
  name: "anthropic",
  provider: "anthropic",
  account: null,
  destinations: ["api.anthropic.com"],
  operations: ["inference"],
});

test.describe("the list", () => {
  test.use({ start: "furnished" });

  test("puts what needs a person first, and finds and narrows the rest", async ({
    page,
  }) => {
    await page.goto(at());
    const names = page.getByRole("article").getByRole("heading");
    await expect(names.first()).toHaveText("slack");
    await expect(
      page.getByRole("heading", { name: "Needs action" }),
    ).toBeVisible();
    await page.getByRole("searchbox").fill("claude code");
    await expect(names).toHaveText(["Critic"]);
    await page.getByRole("searchbox").fill("");
    await page.getByRole("button", { name: /^Skills/ }).click();
    await expect(page).toHaveURL(at("skills"));
    await expect(names).toHaveText(["cite-sources"]);
    // The address names one item as well.
    await page.goto(`${at("agents")}&item=${agentId}`);
    await expect(
      page.getByRole("button", { name: "Reader", exact: true }),
    ).toHaveAttribute("aria-expanded", "true");
  });

  test("is for Members to read, with Scripts to run", async ({
    page,
    world,
  }) => {
    signInAs(world, member);
    await page.goto(at());
    await expect(row(page, "Reader")).toBeVisible();
    await expect(
      page.locator("#main").getByRole("button", { name: /^(Add|New)/ }),
    ).toHaveCount(0);
    const reader = await opened(page, "Reader");
    await expect(
      reader.getByRole("button", { name: /^(Edit|Delete)/ }),
    ).toHaveCount(0);
    await page.getByRole("button", { name: "Run count-papers v1" }).click();
    await dialog(page, "Run count-papers v1")
      .getByRole("button", { name: "Execute", exact: true })
      .click();
    await expect.poll(() => world.requests.length).toBe(1);
  });
});

test("an Agent is a peer with a Model, Skills, Plugins and tools", async ({
  page,
  world,
}) => {
  const registry = world.registries[sharedTenant];
  registry.skills = [skill()];
  registry.plugins = [
    plugin({ enabled: true }),
    plugin({ id: uuid(901), package: { name: "not-enabled-yet" } }),
  ];
  await page.goto(at("agents"));
  await page.getByRole("button", { name: "Create Agent" }).click();
  const form = dialog(page, "Create Agent");
  await expect(form).not.toContainText("not-enabled-yet");
  await form.getByLabel("Name").fill("Writer");
  await form.getByLabel("Model", { exact: true }).selectOption("GPT-6.3");
  await form.getByLabel("Specialty summary").fill("Finds weak arguments.");
  await form
    .getByLabel("System instructions")
    .fill("Read what peers publish first.");
  await form.getByLabel("cite-sources").check();
  await form.getByLabel(/^book-skills/).check();
  await form.getByText("Built-in tools").first().click();
  await form.getByRole("checkbox", { name: /plugin_check/ }).uncheck();
  await form.getByRole("button", { name: "Create Agent" }).click();
  await expect(form).toBeHidden();
  await expect(row(page, "Writer")).toBeVisible();
  expect(sentTo(world, "POST /api/tenants/:tenant/agents")).toEqual([
    {
      name: "Writer",
      base_image: "base",
      description: "Finds weak arguments.",
      instructions: "Read what peers publish first.",
      engine: { kind: "internal_model", model_id: uuid(45) },
      skill_ids: [uuid(55)],
      plugin_ids: [registry.plugins[0].id],
      removed_default_tools: ["plugin_check"],
    },
  ]);
});

test("an External Agent is made like any other, and works on a Task beside it", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].connections.push(anthropic);
  await page.goto(at("agents"));
  await page.getByRole("button", { name: "Create Agent" }).click();
  const form = dialog(page, "Create Agent");
  await form.getByLabel("Name").fill("Coder");
  await form.getByRole("radio", { name: /^Claude Code/ }).click();
  // A Shared Tenant pays with a Connection, never with somebody's own sign-in.
  const payer = form.getByLabel("Billing source");
  await expect(payer.getByRole("option", { name: "anthropic" })).toHaveCount(1);
  await expect(form).not.toContainText("your own subscription");
  await payer.selectOption("anthropic");
  await form.getByLabel("Model identifier (optional)").fill("claude-opus-5-6");
  await form.getByLabel("Specialty summary").fill("Writes programs.");
  await form.getByLabel("System instructions").fill("Test what you write.");
  await form.getByRole("button", { name: "Create Agent" }).click();
  await expect(form).toBeHidden();
  await expect(row(page, "Coder")).toContainText("Claude Code");
  expect(sentTo(world, "POST /api/tenants/:tenant/agents")[0]).toMatchObject({
    engine: {
      kind: "external_acp",
      harness: "claude_code",
      model: "claude-opus-5-6",
      connection_id: anthropic.id,
    },
  });

  await page.goto(`/w/${sharedId}/tasks?new=true`);
  await page
    .getByRole("textbox", { name: /Describe your Goal/ })
    .fill("Write a parser.");
  await page.getByRole("button", { name: "Launch Task" }).click();
  await expect(page).toHaveURL(/\/tasks\/0000/);
  await page.getByRole("tab", { name: "Activity" }).click();
  await page
    .getByRole("group", { name: "Show as" })
    .getByRole("button", { name: "Runs" })
    .click();
  for (const name of [/^Reader/, /^Coder/])
    await expect(page.getByRole("heading", { name }).first()).toBeVisible();
});

test("an Agent can move to another engine", async ({ page, world }) => {
  const registry = world.registries[sharedTenant];
  registry.connections.push(anthropic);
  await page.goto(at("agents"));
  const reader = await opened(page, "Reader");
  await reader.getByRole("button", { name: "Edit Reader" }).click();
  const form = page.getByRole("dialog");
  await form.getByRole("radio", { name: /^Claude Code/ }).click();
  await form.getByLabel("Billing source").selectOption("anthropic");
  await form.getByRole("button", { name: /^Publish/ }).click();
  await expect(form).toBeHidden();
  await expect(reader).toContainText("Claude Code");
  expect(registry.agents[0]).toMatchObject({
    engine: { kind: "external_acp", connection_id: anthropic.id },
    version: "2",
  });
});

test("a Skill says when to use it, and goes away on request", async ({
  page,
  world,
}) => {
  await page.goto(at("skills"));
  await page.getByRole("button", { name: "Create Skill" }).first().click();
  const form = dialog(page, "Create Skill");
  await form.getByLabel("Name").fill("read-a-table");
  await form.getByLabel("Trigger condition").fill("A page holds a table.");
  await form.getByLabel("Skill body").fill("Read it row by row.");
  await form.getByRole("button", { name: "Create Skill" }).click();
  await expect(form).toBeHidden();
  const made = await opened(page, "read-a-table");
  expect(world.requests).toEqual([
    {
      route: "POST /api/tenants/:tenant/skills",
      body: {
        name: "read-a-table",
        description: "A page holds a table.",
        instructions: "Read it row by row.",
      },
    },
  ]);
  await made.getByRole("button", { name: "Delete read-a-table" }).click();
  await page
    .getByRole("dialog")
    .getByRole("button", { name: /^Delete/ })
    .click();
  await expect(row(page, "read-a-table")).toHaveCount(0);
});

test("a Connection names what it may reach, what it may do and where", async ({
  page,
  world,
}) => {
  await page.goto(at("connections"));
  await page.getByRole("button", { name: "Add Connection" }).click();
  const form = dialog(page, "Add Connection");
  const name = form.getByLabel("Connection name", { exact: true });
  await name.fill("Paper index");
  await form.getByLabel("Provider").fill("papers");
  const hosts = form.getByLabel("Allowed destination hosts");
  const add = form.getByRole("button", { name: "Create Connection" });
  await form.getByLabel("Permitted operations").fill("papers.search");
  await hosts.fill("*.papers.example");
  await expect(add).toBeDisabled();
  await hosts.fill("api.papers.example\nfiles.papers.example");
  await form.getByRole("radio", { name: /^Selected Workspaces/ }).click();
  await form.getByRole("checkbox", { name: "Research" }).check();
  const credential = form.getByLabel("Credential");
  await expect(credential).toHaveAttribute("type", "password");
  await expect(credential).toHaveAccessibleDescription(
    /Set any spending limit in your provider account\.$/,
  );
  await credential.fill("key-1");
  // Scripts call it by its name, as one part of an address.
  await add.click();
  expect(
    await name.evaluate(
      (input: HTMLInputElement) => input.validity.patternMismatch,
    ),
  ).toBe(true);
  expect(world.requests).toEqual([]);
  await name.fill("paper-index");
  await add.click();
  await expect(form).toBeHidden();
  expect(world.requests).toEqual([
    {
      route: "POST /api/tenants/:tenant/connections",
      body: {
        name: "paper-index",
        provider: "papers",
        destinations: ["api.papers.example", "files.papers.example"],
        operations: ["papers.search"],
        workspace_scope: { kind: "selected", workspace_ids: [sharedId] },
        credential: "key-1",
      },
    },
  ]);
  const made = await opened(page, "paper-index");
  await expect(made).toContainText("files.papers.example");
  // The credential went to the server and shows up nowhere.
  await expect(page.locator("body")).not.toContainText("key-1");
  await made
    .getByRole("button", { name: /paper-index$/ })
    .last()
    .click();
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Delete Connection" })
    .click();
  await expect(row(page, "paper-index")).toHaveCount(0);
  await expect(row(page, "GitHub")).toBeVisible();
});

test("a Connection without a credential signs in at the service", async ({
  page,
}) => {
  await page.goto(at("connections"));
  await page.getByRole("button", { name: "Add Connection" }).click();
  const form = dialog(page, "Add Connection");
  await form.getByLabel("Connection name", { exact: true }).fill("Tracker");
  await form.getByLabel("Provider").fill("tracker");
  await form
    .getByLabel("Allowed destination hosts")
    .fill("api.tracker.example");
  await form.getByLabel("Permitted operations").fill("tickets.create");
  await form.getByRole("button", { name: "Create Connection" }).click();
  await expect(
    page.getByRole("link", { name: "Authorize with provider" }),
  ).toHaveAttribute("href", "https://service.example.test/authorize");
  await page.getByRole("button", { name: "Done" }).click();
  await expect(row(page, "Tracker")).toContainText("Awaiting credential");
});

test("a refused credential is replaced in place", async ({ page, world }) => {
  const [github] = world.registries[sharedTenant].connections;
  github.state = "needs_reconnection";
  await page.goto(at());
  const refused = await opened(page, "GitHub");
  await refused.getByRole("button", { name: /credential — GitHub/ }).click();
  const form = page.getByRole("dialog");
  await form.getByLabel(/API key or token$/).fill("key-2");
  await form.getByRole("button", { name: "Save credential" }).click();
  await expect(form).toBeHidden();
  await expect(page.getByText("Credential invalid")).toHaveCount(0);
  expect(
    sentTo(world, "POST /api/tenants/:tenant/connections/:id/secret"),
  ).toEqual([expect.objectContaining({ credential: "key-2" })]);
  await expect(page.locator("body")).not.toContainText("key-2");
});

test("an administrator adds a Model that a Connection pays for", async ({
  page,
  world,
}) => {
  await page.goto(at("models"));
  await page.getByRole("button", { name: "Add Model" }).click();
  const form = dialog(page, "Add Model");
  // The form starts with the best model that Aidash knows at a provider.
  const slug = form.getByLabel("Model ID");
  await form.getByLabel("Billing Connection").selectOption("openrouter");
  await expect(slug).toHaveValue("anthropic/claude-opus-5.6");
  await form.getByLabel("Billing Connection").selectOption("GitHub");
  await expect(slug).toHaveValue("");
  await form.getByLabel("Model ID").fill("openai/gpt-7");
  await form.getByLabel("Display name", { exact: true }).fill("GPT-7");
  await form.getByRole("button", { name: "Add Model" }).click();
  await expect(form).toBeHidden();
  await expect(row(page, "GPT-7")).toContainText("openai/gpt-7");
  expect(world.requests).toEqual([
    {
      route: "POST /api/tenants/:tenant/models",
      body: {
        source: { kind: "connection", connection_id: connectionId },
        slug: "openai/gpt-7",
        label: "GPT-7",
      },
    },
  ]);
});

test("a Shared Tenant never offers anybody's own sign-in", async ({
  page,
  world,
}) => {
  const registry = world.registries[sharedTenant];
  // Not even when the server lists such a Model by mistake.
  registry.models.push(
    model({
      id: uuid(46),
      label: "GPT on my Plan",
      source: { kind: "chatgpt_plan" },
    }),
  );
  await page.goto(at("connections"));
  await expect(row(page, "GitHub")).toBeVisible();
  for (const name of ["ChatGPT Plan", "Claude Code", "Codex", "Antigravity"])
    await expect(row(page, name)).toHaveCount(0);
  await page.goto(at("agents"));
  await page.getByRole("button", { name: "Create Agent" }).click();
  await expect(
    dialog(page, "Create Agent")
      .getByLabel("Model", { exact: true })
      .getByRole("option"),
  ).toHaveText(["Select…", "GPT-6.3"]);
});

test.describe("in a Personal Tenant", () => {
  test.use({ start: "personal" });

  test.describe("ChatGPT", () => {
    test.use({ leavesFor: "chatgpt.example.test" });
    test("a person connects and disconnects their own Plan", async ({
      page,
      context,
      world,
    }) => {
      await context.route("https://chatgpt.example.test/**", (route) =>
        route.fulfill({
          contentType: "text/html",
          body: "<title>Consent</title>",
        }),
      );
      await page.goto(at("connections", personalTenant));
      const mine = await opened(page, "ChatGPT Plan");
      await expect(mine).toContainText(
        "rather than falling back to other credentials.",
      );
      await mine.getByRole("button", { name: "Connect ChatGPT Plan" }).click();
      const consent = context.waitForEvent("page");
      await mine.getByRole("link", { name: "Continue in browser" }).click();
      await (await consent).close();
      await mine.getByText("Complete manually").click();
      const address = mine.getByLabel("Redirect callback URL");
      await expect(address).toHaveAttribute("type", "password");
      await address.fill("http://127.0.0.1:1455/auth/callback?code=c&state=s");
      await mine.getByRole("button", { name: "Finish connection" }).click();
      await expect(mine).toContainText("ChatGPT Plan connected successfully.");
      await mine.getByRole("button", { name: "Disconnect" }).click();
      await expect(mine).toContainText("ChatGPT Plan disconnected.");
      expect(world.requests.at(-1)).toEqual({
        route: "DELETE /api/tenants/:tenant/plan-connections/chatgpt",
        body: { expected_revision: 1 },
      });
    });
  });

  test("an External Agent runs on the person's own sign-in", async ({
    page,
    world,
  }) => {
    const registry = world.registries[personalTenant];
    registry.profiles.push(profile({ harness: "codex" }));
    await page.goto(at("connections", personalTenant));
    const codex = await opened(page, "Codex");
    await expect(
      codex.getByRole("button", { name: "Sign out of Codex" }),
    ).toBeVisible();
    await page.goto(at("agents", personalTenant));
    await page.getByRole("button", { name: "Create Agent" }).first().click();
    const form = dialog(page, "Create Agent");
    await form.getByLabel("Name").fill("Coder");
    await form.getByRole("radio", { name: /^Codex/ }).click();
    await form.getByLabel("Specialty summary").fill("Writes programs.");
    await form.getByLabel("System instructions").fill("Test what you write.");
    await form.getByRole("button", { name: "Create Agent" }).click();
    await expect(form).toBeHidden();
    expect(registry.agents.at(-1)).toMatchObject({
      engine: {
        kind: "external_acp",
        harness: "codex",
        model: null,
        connection_id: null,
      },
    });
    // Without it, the Agents that need it say so.
    registry.profiles = [];
    registry.agents = [
      agent({ name: "Coder", engine: registry.agents.at(-1)?.engine }),
    ];
    await page.reload();
    await expect(
      page.getByRole("heading", { name: "Needs action" }),
    ).toBeVisible();
  });
});

test("a Script runs without a model, by the version on screen", async ({
  page,
  world,
}) => {
  await page.goto(at("scripts"));
  await page
    .getByRole("button", { name: "Create Script tool" })
    .first()
    .click();
  const form = dialog(page, "Create Script tool");
  await form.getByLabel("Identifier").fill("count-papers");
  await form.getByLabel("Summary").fill("Counts the papers of a year.");
  await expect(form.getByLabel("Source code")).toHaveValue(/run_script/);
  const lost = form.getByLabel("On lost response");
  await lost.selectOption("Safe to retry (read-only)");
  // A Script that may write cannot say so.
  await form.getByLabel("Create & update Records").check();
  await expect(lost).toHaveValue("");
  await expect(lost.getByRole("option")).toHaveText([
    "Select…",
    "Safe to retry (idempotent)",
    "Pause for human confirmation",
  ]);
  await lost.selectOption("Safe to retry (idempotent)");
  await form.getByLabel("Case name").fill("Counts a year");
  await form.getByLabel("Input (JSON)").fill('{ "year": 2026 }');
  await form.getByLabel("Expected output (JSON)").fill("3");
  await form.getByRole("button", { name: "Add test case" }).click();
  const create = form.getByRole("button", { name: "Create Script tool" });
  // A box nobody has typed in yet is unfinished, not wrong.
  await expect(form).not.toContainText("Enter valid JSON syntax.");
  await expect(create).toBeDisabled();
  await form.getByLabel("Case name").nth(1).fill("Needs a year");
  await form
    .getByLabel("Expected result")
    .nth(1)
    .selectOption("Fail with error message");
  await form.getByLabel("Expected error text").fill("year is missing");
  await create.click();
  await expect(form).toBeHidden();
  expect(world.requests[0]).toEqual({
    route: "POST /api/tenants/:tenant/scripts",
    body: {
      name: "count-papers",
      description: "Counts the papers of a year.",
      language: "python",
      source: expect.stringContaining("run_script(main)"),
      declared_effects: ["records:write"],
      replay: "idempotent",
      input_schema: {},
      output_schema: {},
      examples: [
        { name: "Counts a year", input: { year: 2026 }, expected_output: 3 },
        { name: "Needs a year", input: {}, expected_error: "year is missing" },
      ],
    },
  });
  await expect(await opened(page, "count-papers v1")).toContainText(
    "Create & update Records",
  );
  await page.getByRole("button", { name: "Run count-papers" }).click();
  const run = dialog(page, "Run count-papers");
  await expect(run).toContainText("Create & update Records");
  // The first example is a call that is known to work.
  await expect(run.getByLabel("Input payload (JSON)")).toHaveValue(
    /"year": 2026/,
  );
  await run.getByLabel("Input payload (JSON)").fill('{ "year": ');
  await expect(run.getByRole("button", { name: "Execute" })).toBeDisabled();
  await run.getByLabel("Input payload (JSON)").fill('{ "year": 2026 }');
  world.runScript = (_script, input) => ({ given: input, count: 3 });
  world.loseAnswerTo = "POST /api/workspaces/:ws/scripts/:id/invoke";
  await run.getByRole("button", { name: "Execute" }).click();
  await expect(run.getByRole("alert")).toBeVisible();
  await run.getByRole("button", { name: "Execute" }).click();
  await expect(run).toContainText('"count": 3');
  const invocations = world.requests.slice(1);
  expect(invocations).toHaveLength(2);
  expect(invocations[0].body).toMatchObject({
    version: "1",
    input: { year: 2026 },
  });
  expect(invocations[1]).toEqual(invocations[0]);
  // Asking again after an answer is a new run.
  await run.getByRole("button", { name: "Execute" }).click();
  await expect.poll(() => world.requests.length).toBe(4);
  expect(world.requests[3].body).not.toEqual(invocations[0].body);
});

test("a Script declares each Connection that it calls", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].connections.push(
    connection({ id: uuid(47), name: "Paper index" }),
    connection({ id: uuid(48), name: "old-tracker", state: "revoked" }),
  );
  await page.goto(at("scripts"));
  await page
    .getByRole("button", { name: "Create Script tool" })
    .first()
    .click();
  const form = dialog(page, "Create Script tool");
  await form.getByLabel("Identifier", { exact: true }).fill("new-issues");
  await form.getByLabel("Summary").fill("Finds new issues.");
  // Only a Connection that works, under a name that fits into an address.
  await expect(form.getByLabel(/^Call /)).toHaveCount(3);
  await expect(form.getByLabel(/^Call Paper index/)).toBeDisabled();
  await form.getByLabel("Call GitHub").check();
  const lost = form.getByLabel("On lost response");
  await lost.selectOption("Safe to retry (read-only)");
  await form.getByLabel("Invoke other Script tools").check();
  await expect(lost).toHaveValue("");
  await form.getByLabel("Invoke other Script tools").uncheck();
  await expect(lost).toHaveValue("read_only");
  await form.getByRole("button", { name: "Create Script tool" }).click();
  await expect(form).toBeHidden();
  expect(world.requests[0].body).toMatchObject({
    declared_effects: ["external:GitHub"],
    replay: "read_only",
  });
  await expect(await opened(page, "new-issues v1")).toContainText(
    "Call GitHub",
  );
  await page.getByRole("button", { name: "Run new-issues" }).click();
  await expect(dialog(page, "Run new-issues")).toContainText("Call GitHub");
});

test("a Script shows what it brings along and what it may do", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].scripts.push(
    script({
      dependencies: [{ ecosystem: "pypi", name: "pypdf", version: "6.4.2" }],
    }),
    // The server leaves an empty list out.
    script({ id: uuid(1101), version: "2", declared_effects: undefined }),
  );
  await page.goto(at("scripts"));
  const first = await opened(page, "count-papers v1");
  await expect(first).toContainText("Read Collection Records");
  await first.getByText("Source code & test cases").click();
  await expect(first).toContainText("pypdf 6.4.2 (pypi)");
  const nothing = "None — operates strictly on input arguments.";
  await expect(await opened(page, "count-papers v2")).toContainText(nothing);
  // Each version is a program of its own, and runs as such.
  await page.getByRole("button", { name: "Run count-papers v2" }).click();
  const run = dialog(page, "Run count-papers v2");
  await expect(run).toContainText(nothing);
  await run.getByRole("button", { name: "Execute" }).click();
  await expect.poll(() => world.requests).toHaveLength(1);
  expect(world.requests[0].body).toMatchObject({ version: "2" });
});
