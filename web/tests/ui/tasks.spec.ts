/** The list of Tasks, and how a request becomes one. */
import type { Page } from "@playwright/test";
import { busyTask, criticId, endTask } from "../busy-task.ts";
import {
  agentId,
  consent,
  detail,
  file,
  member,
  minutes,
  personalId,
  personalTenant,
  run,
  sharedId,
  sharedTenant,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { expect, sentTo, test } from "../workspace-fixture.ts";
import { emptyRegistry, signInAs } from "../workspace-server.ts";

const tasks = `/w/${sharedId}/tasks`;
const newTask = "POST /api/workspaces/:ws/tasks";
const request = (page: Page) =>
  page.getByRole("textbox", { name: "Describe your Goal" });
const start = (page: Page) => page.getByRole("button", { name: "Launch Task" });
const summary = (page: Page) =>
  page.getByRole("group", { name: "Execution settings" });
const setup = (page: Page) =>
  page.getByRole("region", { name: "Configure an Agent engine" });
/** The Task that was just started is on the screen. */
const started = (page: Page, title: string) =>
  expect(page.getByRole("heading", { level: 1, name: title })).toBeVisible();
/** What every request says unless the person changed it. */
const usual = {
  initial_participants: 3,
  max_concurrency: 8,
  max_judgment_attempts: 5,
};

test.describe("a Tenant where nothing can work yet", () => {
  test.use({ start: "personal" });
  const home = `/w/${personalId}/tasks`;
  const starter = {
    description: "General-purpose peer Agent.",
    instructions:
      "Review the Goal, choose high-impact work, coordinate with peers, and deliver verified results.",
    skill_ids: [],
    plugin_ids: [],
    removed_default_tools: [],
  };
  test.beforeEach(({ world }) => {
    const { members } = world.registries[personalTenant];
    world.registries[personalTenant] = emptyRegistry(members);
  });

  test("one sign-in, and the request that was already written starts", async ({
    page,
    world,
  }) => {
    await page.goto(home);
    await expect(
      page.getByRole("heading", { name: "Launch your first Task" }),
    ).toBeVisible();
    await expect(start(page)).toBeDisabled();
    await request(page).fill("Compare three papers");
    await start(page).click();
    const card = setup(page);
    await expect(card.getByRole("heading")).toBeFocused();
    await expect(card.getByRole("radio", { name: /^API key/ })).toBeVisible();
    await expect(card.getByRole("radio")).toHaveCount(4);
    await expect(request(page)).toHaveValue("Compare three papers");
    expect(world.requests).toEqual([]);

    await card.getByRole("button", { name: "Sign in to Claude Code" }).click();
    await expect(
      card.getByRole("link", { name: "Continue in browser" }),
    ).toHaveAttribute("href", "https://claude-code.example.test/authorize");
    const address = card.getByLabel("Redirect callback URL");
    // Half an address is refused, and the person can try again.
    await address.fill("http://localhost:1455/callback");
    await card.getByRole("button", { name: "Complete sign-in" }).click();
    await expect(card.getByRole("status")).toContainText(
      "That callback URL wasn't accepted.",
    );
    await expect(address).toHaveValue("");
    const callback_url = "http://localhost:1455/callback?code=abc&state=def";
    await address.fill(callback_url);
    await card.getByRole("button", { name: "Complete sign-in" }).click();

    await started(page, "Compare three papers");
    const [made] = world.registries[personalTenant].agents;
    const profile = "/api/tenants/:tenant/external-agent-profiles/:harness";
    expect(world.requests.slice(2)).toEqual([
      { route: `POST ${profile}/callback`, body: { callback_url } },
      {
        route: "POST /api/tenants/:tenant/agents",
        body: {
          ...starter,
          name: "Claude Code",
          engine: {
            kind: "external_acp",
            harness: "claude_code",
            model: null,
            connection_id: null,
          },
        },
      },
      {
        route: newTask,
        body: {
          ...usual,
          request: "Compare three papers",
          agents: [{ agent_id: made.id, agent_version: "1" }],
        },
      },
    ]);
  });

  test("an API key alone is enough for an External Agent", async ({
    page,
    world,
  }) => {
    await page.goto(home);
    await request(page).fill("Compare three papers");
    await start(page).click();
    const card = setup(page);
    await card.getByRole("radio", { name: /^API key/ }).check();
    await expect(
      card.getByRole("radio", { name: "Anthropic Powers Claude Code" }),
    ).toBeChecked();
    const key = card.getByLabel("Anthropic API key");
    await expect(key).toHaveAccessibleDescription(
      /Set any spending limit in your provider account\.$/,
    );
    await expect(key).toHaveAttribute("type", "password");
    await key.fill("sk-fixture");
    await card.getByRole("button", { name: "Save & continue" }).click();
    await started(page, "Compare three papers");
    expect(sentTo(world, "POST /api/tenants/:tenant/connections")).toEqual([
      {
        name: "Anthropic",
        provider: "anthropic",
        destinations: ["api.anthropic.com"],
        operations: ["inference"],
        workspace_scope: { kind: "all" },
        credential: "sk-fixture",
      },
    ]);
    const { agents, connections } = world.registries[personalTenant];
    expect(agents.map(({ name, engine }) => ({ name, engine }))).toEqual([
      {
        name: "Claude Code",
        engine: {
          kind: "external_acp",
          harness: "claude_code",
          model: null,
          connection_id: connections[0].id,
        },
      },
    ]);
  });

  test("a refused Model does not ask for the key again", async ({
    page,
    world,
  }) => {
    const newModel = "POST /api/tenants/:tenant/models";
    await page.goto(home);
    await request(page).fill("Compare three papers");
    await start(page).click();
    const card = setup(page);
    await card.getByRole("radio", { name: /^API key/ }).check();
    await card.getByRole("radio", { name: /^OpenRouter/ }).check();
    await card.getByLabel("OpenRouter API key").fill("sk-fixture");
    await card.getByLabel("Model ID").fill("openai/gpt-6.3");
    await card.getByLabel("Display name", { exact: true }).fill("GPT-6.3");
    world.failing.add(newModel);
    await card.getByRole("button", { name: "Save & continue" }).click();
    await expect(card.getByRole("alert")).toBeVisible();
    await expect(card.getByRole("status")).toHaveText(
      'Connection "OpenRouter" is active. Specify a model ID to run on it.',
    );
    await expect(card.getByLabel("OpenRouter API key")).toHaveCount(0);
    world.failing.delete(newModel);
    await card.getByRole("button", { name: "Save & continue" }).click();
    await started(page, "Compare three papers");
    const { agents, models, connections } = world.registries[personalTenant];
    expect(connections).toHaveLength(1);
    expect(models.map(({ source }) => source)).toEqual([
      { kind: "connection", connection_id: connections[0].id },
    ]);
    expect(agents.map(({ name, model_id }) => [name, model_id])).toEqual([
      ["GPT-6.3", models[0].id],
    ]);
  });

  test("a refused Model does not lend its key to another provider", async ({
    page,
    world,
  }) => {
    const newModel = "POST /api/tenants/:tenant/models";
    world.session!.harnesses = [];
    world.failing.add(newModel);
    await page.goto(home);
    await request(page).fill("Compare three papers");
    await start(page).click();
    const card = setup(page);
    await card.getByLabel("Anthropic API key").fill("sk-anthropic");
    await card.getByRole("button", { name: "Save & continue" }).click();
    await expect(card.getByRole("alert")).toBeVisible();
    await expect(card.getByLabel("Anthropic API key")).toHaveCount(0);

    await card.getByRole("radio", { name: /^Google/ }).check();
    await card.getByLabel("Google API key").fill("sk-google");
    world.failing.delete(newModel);
    await card.getByRole("button", { name: "Save & continue" }).click();
    await started(page, "Compare three papers");
    const { models, connections } = world.registries[personalTenant];
    expect(connections.map(({ provider }) => provider)).toEqual([
      "anthropic",
      "google",
    ]);
    expect(models.map(({ source }) => source)).toEqual([
      { kind: "connection", connection_id: connections[1].id },
    ]);
  });

  test("an External Agent that the server cannot run is not offered", async ({
    page,
    world,
  }) => {
    world.session!.harnesses = [];
    await page.goto(home);
    await request(page).fill("Compare three papers");
    await start(page).click();
    const card = setup(page);
    await expect(
      card.getByRole("radio", { name: "Anthropic Powers internal Models" }),
    ).toBeChecked();
    for (const name of ["Claude Code", "Codex", "Antigravity"])
      await expect(card).not.toContainText(name);
    // The key pays for a Model then, and the best one is written in already.
    await card.getByLabel("Anthropic API key").fill("sk-fixture");
    await expect(card.getByLabel("Model ID")).toHaveValue("claude-opus-5-6");
    await card.getByRole("button", { name: "Save & continue" }).click();
    await started(page, "Compare three papers");
    const { agents, models } = world.registries[personalTenant];
    expect(models.map(({ slug }) => slug)).toEqual(["claude-opus-5-6"]);
    expect(agents.map(({ name, model_id }) => [name, model_id])).toEqual([
      ["Claude Opus 5.6", models[0].id],
    ]);

    await page.goto(`/t/${personalTenant}/registry?kind=agents`);
    await page.getByRole("button", { name: "Create Agent" }).first().click();
    const form = page.getByRole("dialog", { name: "Create Agent" });
    await expect(
      form.getByRole("radio", { name: /^Internal Model/ }),
    ).toBeVisible();
    await expect(form.getByRole("radio", { name: /^Codex/ })).toHaveCount(0);
  });

  test("a sign-in that is there already is offered, and nothing is forced", async ({
    page,
    world,
  }) => {
    await page.goto(home);
    await request(page).fill("Compare three papers");
    await start(page).click();
    await setup(page).getByRole("button", { name: "Cancel" }).click();
    await expect(setup(page)).toBeHidden();
    await expect(request(page)).toHaveValue("Compare three papers");
    expect(world.requests).toEqual([]);

    // Signed in elsewhere meanwhile: the next start finds that out by itself.
    world.registries[personalTenant].profiles.push({
      harness: "codex",
      state: "active",
      account_label: "aki@example.test",
      credential_generation: 1,
      updated_at: minutes(0),
    });
    await start(page).click();
    await started(page, "Compare three papers");
    expect(
      world.registries[personalTenant].agents.map(({ name }) => name),
    ).toEqual(["Codex"]);
  });
});

test("a key that stopped working is replaced on the spot", async ({
  page,
  world,
}) => {
  const registry = world.registries[sharedTenant];
  registry.connections[1].state = "needs_reconnection";
  await page.goto(tasks);
  await request(page).fill("Compare three papers");
  await start(page).click();
  const card = setup(page);
  // In a Shared Tenant nobody's own subscription is among the ways to pay.
  await expect(card.getByRole("radio")).toHaveCount(2);
  await expect(card).toContainText("Personal subscriptions are never used.");
  await expect(
    card.getByRole("radio", { name: /^Update key for openrouter/ }),
  ).toBeChecked();
  await card.getByLabel("openrouter API key or token").fill("sk-new");
  await card.getByRole("button", { name: "Save credential" }).click();
  await started(page, "Compare three papers");
  expect(world.requests).toEqual([
    {
      route: "POST /api/tenants/:tenant/connections/:id/secret",
      body: { credential: "sk-new", destinations: ["openrouter.ai"] },
    },
    { route: newTask, body: { ...usual, request: "Compare three papers" } },
  ]);
  expect(registry.agents).toHaveLength(1);
});

test("a Member learns whom to ask, and keeps what they wrote", async ({
  page,
  world,
}) => {
  const { members } = world.registries[sharedTenant];
  world.registries[sharedTenant] = emptyRegistry(members);
  signInAs(world, member);
  await page.goto(tasks);
  await request(page).fill("Compare three papers");
  await start(page).click();
  const card = setup(page);
  await expect(card).toContainText(
    "Contact a Tenant Owner or Administrator (Aki and Mio) to finish setup.",
  );
  await expect(
    card.getByRole("textbox", { name: "Request template" }),
  ).toHaveValue(
    new RegExp(
      `configure an API key Connection in Kestrel Lab.*/t/${sharedTenant}/registry\\?kind=connections$`,
    ),
  );
  await expect(card.getByRole("radio")).toHaveCount(0);
  await expect(request(page)).toHaveValue("Compare three papers");
  expect(world.requests).toEqual([]);
});

test("every Agent takes part unless it cannot start or others are picked", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(`${tasks}?new=true`);
  await expect(summary(page)).toContainText("Reader and Critic");
  await expect(summary(page)).toContainText("3 initial, up to 8 concurrent");
  await request(page).fill("Check the figures");
  await start(page).click();
  await started(page, "Check the figures");

  const { connections } = world.registries[sharedTenant];
  Object.assign(connections.find(({ name }) => name === "anthropic") ?? {}, {
    state: "needs_reconnection",
  });
  await page.goto(`${tasks}?new=true`);
  await expect(summary(page)).toContainText(/^Reader\s*3 initial/);
  await request(page).fill("Collect the sources");
  await start(page).click();
  await started(page, "Collect the sources");

  // The last Task had only Reader, which does not keep Critic out of this one.
  Object.assign(connections.find(({ name }) => name === "anthropic") ?? {}, {
    state: "active",
  });
  await page.goto(`${tasks}?new=true`);
  await expect(summary(page)).toContainText("Reader and Critic");
  await request(page).fill("Write the summary");
  await start(page).click();
  await started(page, "Write the summary");
  // The server takes every Agent by itself, so only another choice is named.
  expect(sentTo(world, newTask)).toEqual([
    { ...usual, request: "Check the figures" },
    {
      ...usual,
      request: "Collect the sources",
      agents: [{ agent_id: agentId, agent_version: "1" }],
    },
    { ...usual, request: "Write the summary" },
  ]);
});

test("all Agents that can start are picked, and let go, at once", async ({
  page,
  world,
}) => {
  busyTask(world);
  const { connections } = world.registries[sharedTenant];
  const anthropic = connections.find(({ name }) => name === "anthropic");
  await page.goto(`${tasks}?new=true`);
  await summary(page).getByRole("button", { name: "Customize" }).click();
  const agents = page.getByRole("group", { name: "Participating Agents" });
  const reader = agents.getByRole("checkbox", { name: /^Reader/ });
  const critic = agents.getByRole("checkbox", { name: /^Critic/ });
  const all = agents.getByRole("button", { name: "Select all" });
  const clear = agents.getByRole("button", { name: "Clear selection" });
  await expect(clear).toBeHidden();
  await all.click();
  await expect(reader).toBeChecked();
  await expect(critic).toBeChecked();
  await clear.click();
  await expect(reader).not.toBeChecked();
  await expect(critic).not.toBeChecked();
  await expect(clear).toBeHidden();

  Object.assign(anthropic ?? {}, { state: "needs_reconnection" });
  await page.goto(`${tasks}?new=true`);
  await summary(page).getByRole("button", { name: "Customize" }).click();
  await expect(critic).toBeDisabled();
  await all.click();
  await expect(reader).toBeChecked();
  await expect(critic).not.toBeChecked();
});

test("Agents of both kinds, up to 1024 of them, with a limit and files", async ({
  page,
  world,
}) => {
  busyTask(world);
  world.shelves[sharedId].files.push(
    file(),
    file({ id: uuid(601), path: "papers/paper-2.pdf" }),
  );
  await page.goto(`${tasks}?new=true`);
  const form = page.getByRole("dialog", { name: "New Task" });
  await request(page).fill("Compare three papers\nName the best evidence.");
  await form.getByText("Attach files", { exact: true }).click();
  await form.getByRole("searchbox").fill("paper-2");
  await form.getByRole("button", { name: "Select match" }).click();
  await expect(form.getByText("Input files (1 selected)")).toBeVisible();

  await summary(page).getByRole("button", { name: "Customize" }).click();
  const agents = form.getByRole("group", { name: "Participating Agents" });
  await expect(agents.getByRole("checkbox")).toHaveCount(2);
  await expect(agents).toContainText(/Reader\s*GPT-6\.3/);
  await agents.getByLabel(/^Critic/).check();
  const first = form.getByLabel("Initial Participants");
  const most = form.getByLabel("Max concurrent Participants");
  await expect(first).toHaveValue("3");
  await expect(most).toHaveValue("8");
  // More at the start than at once makes no sense, so the limit follows.
  await first.fill("40");
  await expect(most).toHaveValue("40");
  await most.fill("1025");
  await form.getByText("Title & judgment cap").click();
  await form.getByLabel("Task title", { exact: true }).fill("Three papers");
  await form.getByLabel("Max judgment attempts").fill("7");
  await start(page).click();
  await expect(most).toBeFocused();
  expect(world.requests).toEqual([]);
  await most.fill("1024");
  await start(page).click();
  await started(page, "Three papers");
  expect(world.requests).toEqual([
    {
      route: newTask,
      body: {
        request: "Compare three papers\nName the best evidence.",
        title: "Three papers",
        initial_participants: 40,
        max_concurrency: 1024,
        max_judgment_attempts: 7,
        input_file_ids: [uuid(601)],
        agents: [{ agent_id: criticId, agent_version: "1" }],
      },
    },
  ]);
});

test("an Agent without a working engine says why it cannot be picked", async ({
  page,
  world,
}) => {
  busyTask(world);
  const { connections } = world.registries[sharedTenant];
  Object.assign(connections.find(({ name }) => name === "anthropic") ?? {}, {
    state: "needs_reconnection",
  });
  await page.goto(`${tasks}?new=true`);
  await summary(page).getByRole("button", { name: "Customize" }).click();
  const critic = page.getByRole("checkbox", { name: /^Critic/ });
  await expect(critic).toBeDisabled();
  await expect(critic).toHaveAccessibleName(/^Critic .+/);
  await expect(page.getByRole("checkbox", { name: /^Reader/ })).toBeEnabled();
});

test("a correction in the middle of the request goes where the cursor is", async ({
  page,
}) => {
  await page.goto(tasks);
  await request(page).fill("Compare papers");
  await request(page).evaluate((field: HTMLTextAreaElement) =>
    field.setSelectionRange(8, 8),
  );
  await request(page).pressSequentially("three ");
  await expect(request(page)).toHaveValue("Compare three papers");
});

test("a request survives another screen and a dialog closed by accident", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(tasks);
  await page.locator("#main").getByRole("button", { name: "New Task" }).click();
  await request(page).fill("A long request");
  await page.keyboard.press("Escape");
  await expect(request(page)).toBeHidden();
  const rail = page.getByRole("navigation", { name: "Primary navigation" });
  await rail.getByRole("link", { name: "Library" }).click();
  await page.getByRole("link", { name: "New Task" }).click();
  await expect(request(page)).toHaveValue("A long request");
  await page.keyboard.press("Escape");
  // Another Workspace is another place, with nothing of this one in it.
  await page.getByRole("button", { name: /^Change Workspace/ }).click();
  await page.getByRole("link", { name: "Aki", exact: true }).click();
  await expect(page).toHaveURL(`/w/${personalId}/tasks`);
  await expect(request(page)).toHaveValue("");
});

test("the list separates what is open, waiting and finished", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.tasks.push(
    detail({ updated_at: minutes(-3) }),
    detail({
      id: uuid(21),
      title: "Ask Ren",
      status: "waiting_for_human",
      requester_identity_id: member,
      duty_event_id: uuid(1220),
    }),
    detail({ id: uuid(22), title: "Old work", status: "completed" }),
  );
  shelf.approvals.push(consent());
  await page.goto(tasks);
  const rows = page.locator("#main").getByRole("link");
  const show = page.getByRole("group", { name: "Status filter" });
  await expect(show.getByRole("button")).toHaveText([
    /^Active\s*2$/,
    /^Needs input\s*2$/,
    /^Completed\s*1$/,
    /^All\s*3$/,
  ]);
  // The last one to change comes first.
  await expect(rows).toHaveText([/^Ask Ren/, /^Compare three papers/]);
  await show.getByRole("button", { name: /^Needs input/ }).click();
  await expect(rows.first()).toHaveText(/Ren.*Triggered by Duty/);
  await expect(rows.last()).toContainText("1 approval pending");
  await show.getByRole("button", { name: /^Completed/ }).click();
  await expect(rows).toHaveText([/^Old work/]);
  await show.getByRole("button", { name: /^All/ }).click();
  await page.getByLabel("Filter Tasks by title").fill("compare");
  await expect(rows).toHaveText([/^Compare three papers/]);
  await page.getByLabel("Filter Tasks by title").fill("nothing like it");
  await expect(page.getByText("No Tasks match your filter.")).toBeVisible();
});

test("the newest work of many Runs still answers at once", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].tasks.push(
    detail({
      initial_participants: 1024,
      max_concurrency: 1024,
      runs: Array.from({ length: 1024 }, (_, index) =>
        run({ id: uuid(30_000 + index) }),
      ),
    }),
  );
  await page.goto(`${tasks}?new=true`);
  await expect(summary(page)).toContainText(/^Reader\s*3 initial/);
});

const completion = {
  "en-US": {
    region: "Task completion summary",
    title: "Task completed — Goal verified",
    ended: /^Completed .*\d/,
    footer: /^This Task is complete\./,
    closed: /This Task is closed/,
    answer: "View final answer",
    dialog: "Accepted Deliverable",
    another: "New Task",
    activity: "Activity",
    conversation: "Conversation",
    runs: "Runs",
  },
  "ja-JP": {
    region: "タスク完了サマリー",
    title: "タスク完了 — ゴール達成が確認されました",
    ended: /\d.* 完了$/,
    footer: /^このタスクは完了しました。/,
    closed: /このタスクは終了しているため/,
    answer: "最終回答を表示",
    dialog: "採用された最終成果物",
    another: "新規タスクを作成",
    activity: "アクティビティ",
    conversation: "会話",
    runs: "Run の一覧",
  },
};
for (const [locale, copy] of Object.entries(completion))
  test(`a completed Task says so wherever one looks (${locale})`, async ({
    page,
    world,
  }) => {
    await page.addInitScript(
      (value) => localStorage.setItem("aidash-locale", value),
      locale,
    );
    endTask(busyTask(world));
    await page.goto(`${tasks}/${taskId}`);
    const banner = page.getByRole("region", { name: copy.region });
    const complete = async () => {
      await expect(banner).toBeInViewport({ ratio: 1 });
      await expect(
        banner.getByRole("heading", { name: copy.title }),
      ).toBeVisible();
      await expect(banner.getByRole("time")).toHaveText(copy.ended);
      await banner.getByRole("button", { name: "comparison.md v2" }).click();
      const viewer = page.getByRole("dialog", { name: "comparison.md" });
      await expect(viewer).toContainText("The second paper has the best");
      await page.keyboard.press("Escape");
      await banner.getByRole("button", { name: copy.answer }).click();
      const answer = page.getByRole("dialog", { name: copy.dialog });
      await expect(answer).toContainText("The second paper has the best");
      await page.keyboard.press("Escape");
      await expect(answer).toHaveCount(0);
    };
    await complete();
    await expect(page.getByText(copy.footer)).toBeVisible();
    await expect(page.getByText(copy.closed)).toHaveCount(0);

    await page.getByRole("tab", { name: copy.activity }).click();
    await expect(page.locator(".task-graph")).toBeVisible();
    await complete();
    await page.getByRole("button", { name: copy.runs, exact: true }).click();
    await expect(page.locator(".task-graph")).toHaveCount(0);
    await complete();

    await banner.getByRole("link", { name: copy.another }).click();
    await expect(page).toHaveURL(new RegExp(`${tasks}\\?new=true$`));
  });

for (const status of ["active", "stopped", "failed"] as const)
  test(`a Task that is ${status} is not shown as completed`, async ({
    page,
    world,
  }) => {
    const shelf = busyTask(world);
    shelf.tasks[0].status = status;
    await page.goto(`${tasks}/${taskId}`);
    const banner = page.getByRole("region", {
      name: "Task completion summary",
    });
    const closed = page.getByText(/This Task is closed/);
    if (status === "active")
      await expect(
        page.getByRole("textbox", { name: "Message" }),
      ).toBeVisible();
    else await expect(closed).toBeVisible();
    await expect(page.getByText(/^This Task is complete\./)).toHaveCount(0);
    await expect(banner).toHaveCount(0);
    await page.getByRole("tab", { name: "Activity" }).click();
    await expect(page.locator(".task-graph .task")).toBeVisible();
    await expect(page.locator(".task-graph .task")).not.toHaveClass(
      /\bcompleted\b/,
    );
    await expect(banner).toHaveCount(0);
    await page.getByRole("button", { name: "Runs", exact: true }).click();
    await expect(
      page.getByRole("region", { name: "Run Kanban board" }),
    ).toBeVisible();
    await expect(banner).toHaveCount(0);
  });

test("on a phone the completion leaves room for the conversation", async ({
  page,
  world,
}) => {
  endTask(busyTask(world));
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(`${tasks}/${taskId}`);
  const banner = page.getByRole("region", { name: "Task completion summary" });
  await expect(
    banner.getByRole("button", { name: "View final answer" }),
  ).toBeInViewport();
  expect((await banner.boundingBox())!.height).toBeLessThan(844 / 3);
  expect(
    await banner.evaluate((box) => box.scrollWidth <= box.clientWidth),
  ).toBe(true);
});
