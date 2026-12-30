/** Plugins of a Tenant: brought in, tested, and enabled by a person alone. */
import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import {
  agent,
  agentId,
  digest,
  minutes,
  owner,
  plugin,
  sharedId,
  sharedTenant,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { expect, test } from "../workspace-fixture.ts";

const plugins = `/t/${sharedTenant}/registry?kind=plugins`;
const TEST = "POST /api/tenants/:tenant/plugins/:plugin/test";
const ENABLE = "POST /api/tenants/:tenant/plugins/:plugin/enable";
const row = (page: Page, name = "book-skills") =>
  page.getByRole("article").filter({
    has: page.getByRole("heading", { name: new RegExp(`^${name}`) }),
  });

/** Opens the row, which holds everything about the Plugin. */
const unfold = (page: Page, name = "book-skills") =>
  row(page, name).getByRole("button", { name, exact: true }).click();

test("a folder that a Task published becomes a Plugin only by a person's decision", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  const registry = world.registries[sharedTenant];
  await page.goto(`/w/${sharedId}/tasks/${taskId}`);
  await page.getByRole("button", { name: /book-skills v1/ }).click();
  await page.getByRole("link", { name: "Import as Plugin" }).click();
  const add = page.getByRole("dialog", { name: "Import Plugin" });
  await expect(
    add.getByRole("button", { name: "Task Artifact" }),
  ).toHaveAttribute("aria-pressed", "true");
  await expect(add.getByLabel("Artifact folder", { exact: true })).toHaveValue(
    uuid(501),
  );
  await expect(add.getByLabel("Version")).toHaveValue("1");
  await add
    .getByRole("button", { name: "Import snapshot", exact: true })
    .click();
  expect(world.requests).toEqual([
    {
      route: "POST /api/tenants/:tenant/plugins",
      body: {
        source: { kind: "artifact", artifact_id: uuid(501), version: 1 },
        workspace_id: sharedId,
      },
    },
  ]);

  const trial = page.getByRole("dialog", {
    name: "Isolated test: book-skills",
  });
  await expect(trial).toContainText("passing does not enable the Plugin");
  await trial.getByLabel("Tool name", { exact: true }).fill("find");
  await trial.getByLabel("Arguments (JSON)").fill('{ "q": "ocr" }');
  await trial.getByRole("button", { name: "Run isolated test" }).click();
  await expect(trial).toContainText("Passed");
  await trial.getByRole("button", { name: "Cancel" }).click();
  expect(world.requests.at(-1)).toEqual({
    route: TEST,
    body: {
      components: [{ skill: "read-a-book" }, { server: "search" }],
      calls: [{ server: "search", tool: "find", arguments: { q: "ocr" } }],
    },
  });

  // Neither the test nor a met Goal enables it.
  await expect(row(page)).toContainText("Disabled");
  await expect(row(page)).toContainText("Passed");
  shelf.tasks[0].status = "completed";
  await page.goto(plugins);
  await unfold(page);
  await expect(row(page)).toContainText("Disabled");
  expect(registry.plugins[0].enabled).toBe(false);

  await page
    .getByRole("button", { name: "Save & enable — book-skills" })
    .click();
  const enable = page.getByRole("dialog", {
    name: "Save & enable book-skills",
  });
  await expect(enable).toContainText(
    "Passing tests, Goal judgments, or Marketplace listings never enable a Plugin automatically",
  );
  const keep = enable.getByLabel("Persist Plugin data across Runs");
  await expect(keep).not.toBeChecked();
  await enable.getByRole("button", { name: "Save & enable" }).click();
  await expect(row(page)).toContainText("Isolated per Run");
  await expect(row(page).getByText("Enabled", { exact: true })).toBeVisible();
  expect(world.requests.at(-1)).toEqual({
    route: ENABLE,
    body: { keeps_data: false },
  });
  expect(registry.plugins[0].saved_by).toBe(owner);
});

test("a required part that was skipped fails the workflow test", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].plugins.push(
    plugin({
      package: {
        servers: {},
        findings: [
          {
            component: { skill: "scan-pages" },
            outcome: "skipped",
            reason: "invalid_frontmatter",
            detail: "description is missing",
          },
        ],
      },
    }),
  );
  await page.goto(plugins);
  await unfold(page);
  await page.getByRole("button", { name: "Run test — book-skills" }).click();
  const trial = page.getByRole("dialog", {
    name: "Isolated test: book-skills",
  });
  await expect(trial.getByLabel("Skill: scan-pages")).toBeChecked();
  await trial.getByRole("button", { name: "Run isolated test" }).click();
  await expect(trial).toContainText("Failed");
  await expect(trial).toContainText(
    "Skill: scan-pages — was skipped despite being required",
  );
  await expect(trial).toContainText("description is missing");
  await trial.getByRole("button", { name: "Close" }).click();
  await expect(row(page)).toContainText("Failed");

  // Enabling it anyway is possible, once the person says that they know.
  await page
    .getByRole("button", { name: "Save & enable — book-skills" })
    .click();
  const enable = page.getByRole("dialog", {
    name: "Save & enable book-skills",
  });
  const confirm = enable.getByRole("button", { name: "Save & enable" });
  await expect(enable).toContainText("The most recent isolated test failed:");
  await expect(confirm).toBeDisabled();
  await enable
    .getByLabel(/I understand the risks and want to enable this Plugin anyway/)
    .check();
  await confirm.click();
  await expect(row(page).getByText("Enabled", { exact: true })).toBeVisible();
});

test("a server that answers is not yet a tool that works", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].plugins.push(plugin());
  await page.goto(plugins);
  await unfold(page);
  await page.getByRole("button", { name: "Run test — book-skills" }).click();
  const trial = page.getByRole("dialog", {
    name: "Isolated test: book-skills",
  });
  await trial.getByRole("button", { name: "Run isolated test" }).click();
  await expect(trial).toContainText(
    "MCP server: search — connected, but no tool invocation verified it works",
  );
  await trial.getByLabel("Arguments (JSON)").fill("{ broken");
  await trial.getByLabel("Tool name", { exact: true }).fill("find");
  await expect(trial).toContainText("Enter valid JSON syntax.");
  await expect(
    trial.getByRole("button", { name: "Run isolated test" }),
  ).toBeDisabled();
  expect(world.requests).toHaveLength(1);
});

test("a server left out of the test takes its calls with it", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].plugins.push(
    plugin({ package: { servers: { search: {}, notes: {} } } }),
  );
  await page.goto(plugins);
  await unfold(page);
  await page.getByRole("button", { name: "Run test — book-skills" }).click();
  const trial = page.getByRole("dialog", {
    name: "Isolated test: book-skills",
  });
  const tool = trial.getByLabel("Tool name", { exact: true });
  await expect(tool).toHaveCount(2);
  await trial.getByLabel("MCP server: search").uncheck();
  await tool.fill("list");
  await trial.getByRole("button", { name: "Run isolated test" }).click();
  await expect(trial).toContainText("Checked");
  expect(world.requests).toEqual([
    {
      route: TEST,
      body: {
        components: [{ skill: "read-a-book" }, { server: "notes" }],
        calls: [{ server: "notes", tool: "list", arguments: {} }],
      },
    },
  ]);
});

test("a test of another copy says nothing about this one", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].plugins.push(
    plugin({
      last_check: {
        digest: digest("0"),
        findings: [],
        problems: [],
        checked_at: minutes(-30),
      },
    }),
  );
  await page.goto(plugins);
  await unfold(page);
  await expect(row(page)).toContainText("Untested");
  await page
    .getByRole("button", { name: "Save & enable — book-skills" })
    .click();
  await expect(
    page.getByText("This snapshot has not been tested yet."),
  ).toBeVisible();
});

test("GitHub and Marketplace sources name one exact copy", async ({
  page,
  world,
}) => {
  await page.goto(plugins);
  await page.getByRole("button", { name: "Import Plugin" }).first().click();
  const add = page.getByRole("dialog", { name: "Import Plugin" });
  const submit = add.getByRole("button", {
    name: "Import snapshot",
    exact: true,
  });
  const url = add.getByLabel("Commit-pinned directory URL");
  await url.fill("https://github.com/example/skills/tree/main/books");
  await expect(add).toContainText("not a branch or tag");
  await expect(submit).toBeDisabled();
  const commit = "0123456789abcdef0123456789abcdef01234567";
  const pinned = `https://github.com/example/skills/tree/${commit}/books`;
  await url.fill(pinned);
  await submit.click();
  await page.getByRole("button", { name: "Cancel" }).click();
  await page.getByRole("button", { name: "Import Plugin" }).click();
  await add.getByRole("button", { name: "Marketplace" }).click();
  await add.getByLabel("Marketplace package ID").fill("example/books");
  await expect(submit).toBeDisabled();
  await add.getByLabel("Version").fill("1.4.0");
  await submit.click();
  await expect(add).toBeHidden();
  expect(world.requests.map(({ body }) => body)).toEqual([
    { source: { kind: "github", url: pinned } },
    {
      source: {
        kind: "marketplace",
        plugin_id: "example/books",
        version: "1.4.0",
      },
    },
  ]);
});

test("saved data is one version for each Agent, and no save is lost", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  const tool = plugin({ enabled: true, keeps_data: true, saved_by: owner });
  const saved = {
    agent_id: agentId,
    plugin_id: tool.id,
    version: 3,
    files: [{ path: "index.json", size_bytes: 40 }],
    updated_at: minutes(-9),
  };
  const registry = world.registries[sharedTenant];
  registry.plugins.push(tool);
  registry.agents = [agent({ plugin_ids: [tool.id] })];
  shelf.pluginData.push(saved);
  await page.goto(plugins);
  await unfold(page);
  await expect(row(page)).toContainText("Persisted across Runs");
  await page
    .getByRole("button", { name: "Manage storage — book-skills" })
    .click();
  const data = page.getByRole("dialog", {
    name: "Plugin storage: book-skills",
  });
  await expect(data).toContainText(
    "Concurrent saves against a stale version fail with a conflict",
  );
  await expect(data).toContainText("index.json");
  await data.getByRole("button", { name: "Clear stored data" }).click();
  // A Run saves while the person decides.
  saved.version = 4;
  saved.files.push({ path: "newer.json", size_bytes: 60 });
  await page
    .getByRole("dialog", { name: "Clear this Agent's stored Plugin data?" })
    .getByRole("button", { name: "Clear stored data" })
    .click();
  await expect(data.getByRole("alert")).toContainText(
    "A Run saved v4 while you were viewing this dialog, so deletion was aborted.",
  );
  await expect(data).toContainText("newer.json");
  await data.getByRole("button", { name: "Clear stored data" }).click();
  await page
    .getByRole("dialog", { name: "Clear this Agent's stored Plugin data?" })
    .getByRole("button", { name: "Clear stored data" })
    .click();
  await expect(data).toContainText(
    "No persisted data saved for this Agent yet.",
  );
  expect(world.requests.map(({ body }) => body)).toEqual([
    { files: [], expected_version: 3 },
    { files: [], expected_version: 4 },
  ]);
  await data.getByLabel("Persist Plugin data across Runs").click();
  await expect(
    data.getByLabel("Persist Plugin data across Runs"),
  ).not.toBeChecked();
  expect(tool.keeps_data).toBe(false);
});
