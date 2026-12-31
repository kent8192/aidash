/** The Tenant Configurator: a stream beside the screen it changes. */
import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import { restrictedId } from "../furnished-world.ts";
import {
  administrator,
  connection,
  duty,
  member,
  personalTenant,
  sharedId,
  sharedTenant,
  skill,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, sentTo, test } from "../workspace-fixture.ts";
import { signInAs, type World } from "../workspace-server.ts";

const registry = `/t/${sharedTenant}/registry`;
const opened = `${registry}?configurator=new`;
const say = "POST /api/tenants/:tenant/configurator/sessions/:session/messages";
const messages = /\/configurator\/sessions\/[^/]+\/messages$/;

const panel = (page: Page) =>
  page.getByRole("complementary", { name: "Tenant Configurator" });
const prompt = (page: Page) => page.getByRole("textbox", { name: "Message" });
const row = (page: Page, name: string) =>
  page
    .getByRole("article")
    .filter({ has: page.getByRole("heading", { name, exact: true }) });
const ask = async (page: Page, text: string) => {
  await prompt(page).fill(text);
  await prompt(page).press("Enter");
};

/** A turn that adds a Skill and says so. */
const addsSkill = (world: World) => () => [
  { say: "I look at what is there. " },
  {
    tool: "skill_upsert",
    arguments: { name: "cite-sources" },
    does: () => {
      const added = skill();
      world.registries[sharedTenant].skills.push(added);
      return {
        result: { id: added.id, version: "1" },
        diffs: [
          {
            tool_call_id: null,
            change: "created" as const,
            target_kind: "skill" as const,
            target_id: added.id,
            label: "cite-sources",
            fields: [
              {
                field: "instructions",
                before: null,
                after: "Name the author and the page.",
              },
            ],
          },
        ],
      };
    },
  },
  { say: "The Skill **cite-sources** is ready." },
];

test("a turn shows what it does while it does it, and the screen beside it changes", async ({
  page,
  world,
  pace,
}) => {
  world.configure = addsSkill(world);
  await page.goto(registry);
  await expect(page.locator("#main h1")).toHaveText("Registry");
  await page.keyboard.press("c");
  await expect(prompt(page)).toBeFocused();
  const turn = await pace(messages);
  await ask(page, "Add a Skill for citing sources");
  const log = panel(page).getByRole("log");
  await expect(log).toContainText("Add a Skill for citing sources");
  await expect(prompt(page)).toHaveValue("");

  await turn.until("tool_start");
  await expect(log).toContainText("I look at what is there.");
  await expect(log).toContainText(/Save Skill\s*cite-sources/);
  await expect(log).toContainText("Executing…");
  // A new prompt can be written meanwhile, but not sent.
  await prompt(page).fill("And another");
  await expect(
    panel(page).getByRole("button", { name: "Send" }),
  ).toBeDisabled();

  await turn.until("diff");
  await expect(log).not.toContainText("Executing…");
  const change = log.getByRole("region", {
    name: "Created Skill: cite-sources",
  });
  await expect(change.getByRole("insertion")).toContainText(
    "Name the author and the page.",
  );
  await expect(row(page, "cite-sources")).toContainText("Updated just now");

  await turn.finish();
  await expect(log).toContainText("The Skill cite-sources is ready.");
  await expect(panel(page).getByRole("button", { name: "Send" })).toBeEnabled();
  await expect(prompt(page)).toHaveValue("And another");
  await expect(
    panel(page).getByRole("button", {
      name: "Sessions: Add a Skill for citing sources",
    }),
  ).toBeVisible();
  // Nothing is told twice once the stored answer replaces the stream.
  await expect(log.getByRole("article")).toHaveCount(1);
  await expect(change).toHaveCount(1);

  await change.getByRole("link", { name: "Open cite-sources" }).click();
  await expect(page).toHaveURL(/item=/);
  await expect(panel(page)).toBeVisible();
});

test("a server that cannot stream answers at once", async ({ page, world }) => {
  world.streams = false;
  world.configure = addsSkill(world);
  await page.goto(opened);
  await ask(page, "Add a Skill");
  await expect(panel(page).getByRole("log")).toContainText(
    "The Skill cite-sources is ready.",
  );
  await expect(row(page, "cite-sources")).toContainText("Updated just now");
});

test("a broken stream says so, and the session brings the rest", async ({
  page,
  world,
}) => {
  world.configure = addsSkill(world);
  world.breakTurnAfter = 3;
  const session = "GET /api/tenants/:tenant/configurator/sessions/:session";
  world.failing.add(session);
  await page.goto(opened);
  await ask(page, "Add a Skill");
  const log = panel(page).getByRole("log");
  await expect(log).toContainText("Stream interrupted.");
  // The prompt arrived, so it does not come back to be sent twice.
  await expect(prompt(page)).toHaveValue("");
  world.failing.clear();
  await catchUp(page);
  await expect(log).toContainText("The Skill cite-sources is ready.");
  await expect(log).not.toContainText("Stream interrupted.");
  expect(sentTo(world, say)).toHaveLength(1);
});

test("a prompt that went nowhere comes back", async ({ page, world }) => {
  world.failing.add(say);
  await page.goto(opened);
  await ask(page, "Add a Skill");
  await expect(panel(page).getByRole("alert")).toContainText(
    "Couldn't process that request.",
  );
  await expect(prompt(page)).toHaveValue("Add a Skill");
});

test("a slash lists the commands, and the keyboard picks one", async ({
  page,
  world,
}) => {
  await page.goto(opened);
  await prompt(page).fill("/");
  const list = panel(page).getByRole("listbox", { name: "Slash commands" });
  await expect(list.getByRole("option")).toHaveText([
    /^\/model/,
    /^\/skill/,
    /^\/agent/,
    /^\/plugin/,
    /^\/script/,
    /^\/connection/,
    /^\/workspace/,
  ]);
  await prompt(page).press("ArrowDown");
  await expect(list.getByRole("option", { selected: true })).toContainText(
    "/skill",
  );
  // The first Escape closes the list, not the panel.
  await prompt(page).press("Escape");
  await expect(list).toHaveCount(0);
  await expect(panel(page)).toBeVisible();
  await prompt(page).fill("/wo");
  await prompt(page).press("Enter");
  await expect(prompt(page)).toHaveValue("/workspace ");
  await expect(panel(page)).toContainText("Provide a name and an access level");
  expect(world.requests).toEqual([]);
  await prompt(page).pressSequentially("Payroll");
  await prompt(page).press("Shift+Enter");
  await prompt(page).pressSequentially("Restricted");
  await prompt(page).press("Enter");
  await expect(panel(page).getByRole("log")).toContainText(
    "Nothing to change.",
  );
  expect(sentTo(world, say)).toEqual([
    { prompt: "/workspace Payroll\nRestricted" },
  ]);
});

const engineOf = (page: Page) =>
  panel(page).getByRole("group", { name: "Model and payment" });

test("the panel says which model answers and who pays, and offers no choice", async ({
  page,
  world,
}) => {
  await page.goto(opened);
  await expect(engineOf(page)).toHaveText("Claude Opus 5.6 · OpenRouter");
  await expect(panel(page).getByRole("combobox")).toHaveCount(0);
  // A key of a maker comes before the gateway, and the operator before both.
  const own = world.registries[sharedTenant];
  own.connections.push(
    connection({
      id: uuid(70_001),
      name: "google",
      provider: "google",
      operations: ["inference"],
    }),
  );
  await page.reload();
  await expect(engineOf(page)).toHaveText("Gemini 4 Neon · Google API key");
  own.configurator.lent = "House model";
  await page.reload();
  await expect(engineOf(page)).toHaveText("House model · Server operator");
  await ask(page, "What is here?");
  await expect(panel(page).getByRole("log")).toContainText(
    "Nothing to change.",
  );
  expect(sentTo(world, say)).toEqual([{ prompt: "What is here?" }]);
});

test("where only the operator can pay, nobody is sent to connect an account", async ({
  page,
  world,
}) => {
  const own = world.registries[sharedTenant].configurator;
  own.accepts_accounts = false;
  await page.goto(`/t/${sharedTenant}/settings`);
  await expect(page.getByRole("heading", { name: "Settings" })).toBeVisible();
  await expect(page.getByLabel("Model", { exact: true })).toHaveCount(0);
  await page.goto(opened);
  await expect(panel(page)).toContainText(
    "The server operator hasn't provided a model for the Configurator yet.",
  );
  await expect(
    page.getByRole("region", {
      name: "Connect an account to use the Configurator",
    }),
  ).toHaveCount(0);
  own.lent = "House model";
  await catchUp(page);
  await expect(engineOf(page)).toHaveText("House model · Server operator");
});

test("another account pays only after the person agreed", async ({
  page,
  world,
}) => {
  world.registries[sharedTenant].connections.push(
    connection({
      id: uuid(70_001),
      name: "anthropic",
      provider: "anthropic",
      operations: ["inference"],
    }),
  );
  let turns = 0;
  world.configure = () =>
    (turns += 1) === 1
      ? [
          {
            card: {
              kind: "approve_payer",
              from: "anthropic",
              to: { label: "Claude Opus 5.6", payer: "openrouter" },
              reason: "usage_limit",
            },
          },
        ]
      : [{ say: "Here is the rest." }];
  await page.goto(opened);
  await expect(engineOf(page)).toContainText("Anthropic API key");
  await ask(page, "Add a Skill");
  const card = panel(page).getByRole("region", {
    name: "Usage limit reached: Anthropic API key",
  });
  await expect(card).toContainText("Nothing switches without your approval.");
  await card
    .getByRole("button", { name: "Approve & continue with OpenRouter" })
    .click();
  const log = panel(page).getByRole("log");
  await expect(log).toContainText("Here is the rest.");
  await expect(card).toContainText("Approved for this session.");
  await expect(card.getByRole("button")).toHaveCount(0);
  await expect(engineOf(page)).toHaveText("Claude Opus 5.6 · OpenRouter");
  expect(sentTo(world, say)).toEqual([
    { prompt: "Add a Skill" },
    { approve: "openrouter" },
  ]);
  await expect(prompt(page)).toHaveValue("");
});

test("an account that nobody agreed to is not asked for later", async ({
  page,
  world,
}) => {
  let turns = 0;
  world.configure = () =>
    (turns += 1) === 1
      ? [
          {
            card: {
              kind: "approve_payer",
              from: "chatgpt_plan",
              to: { label: "Claude Opus 5.6", payer: "openrouter" },
              reason: "disconnected",
            },
          },
        ]
      : [{ say: "Never mind." }];
  await page.goto(opened);
  await ask(page, "Add a Skill");
  const card = panel(page).getByRole("region", {
    name: "No longer connected: ChatGPT Plan",
  });
  await expect(card.getByRole("button")).toHaveCount(1);
  await ask(page, "Leave it");
  await expect(panel(page).getByRole("log")).toContainText("Never mind.");
  await expect(card).toContainText("This request is over.");
  await expect(card.getByRole("button")).toHaveCount(0);
});

test("an administrator sets one Model for the Configurator, or none", async ({
  page,
  world,
}) => {
  const own = world.registries[sharedTenant];
  own.configurator.lent = "House model";
  await page.goto(`/t/${sharedTenant}/settings`);
  const choice = page.getByLabel("Model", { exact: true });
  await expect(choice).toHaveValue("");
  await expect(page.locator("#main")).toContainText(
    "The server operator provides House model",
  );
  const save = page
    .locator("form", { has: choice })
    .getByRole("button", { name: "Save" });
  await expect(save).toBeDisabled();
  await choice.selectOption("GPT-6.3");
  await save.click();
  await expect(save).toBeDisabled();
  expect(own.configurator.model_id).toBe(own.models[0].id);
  await choice.selectOption("Automatic (best model of a connected account)");
  await save.click();
  await expect(save).toBeDisabled();
  expect(sentTo(world, "PUT /api/tenants/:tenant/configurator/model")).toEqual([
    { model_id: own.models[0].id },
    { model_id: null },
  ]);
});

test("a credential goes from the person to the server, never through the Configurator", async ({
  page,
  world,
}) => {
  const draft = connection({
    id: uuid(70_002),
    name: "linear",
    provider: "linear",
    state: "needs_reconnection",
    destinations: [],
  });
  world.registries[sharedTenant].connections.push(draft);
  world.configure = (text) =>
    text.startsWith("Connect")
      ? [
          { say: "I prepared the Connection." },
          {
            card: {
              kind: "secret_input",
              connection_id: draft.id,
              name: "linear",
              provider: "linear",
              suggested_hosts: ["api.linear.app"],
            },
          },
        ]
      : [{ say: "Linear works." }];
  await page.goto(opened);
  await ask(page, "Connect Linear");
  const card = panel(page).getByRole("region", {
    name: "Enter credential for linear",
  });
  await expect(card).toContainText("Direct human action required");
  await expect(card.getByLabel("Allowed destination hosts")).toHaveValue(
    "api.linear.app",
  );
  const key = card.getByLabel("linear API key or token");
  await expect(key).toHaveAccessibleDescription(
    /Set any spending limit in your provider account\.$/,
  );
  await key.fill("lin_secret");
  await card.getByRole("button", { name: "Save credential" }).click();
  await expect(card).toContainText("Credential saved securely.");
  await card.getByRole("button", { name: "Continue" }).click();
  await expect(panel(page).getByRole("log")).toContainText("Linear works.");
  expect(
    sentTo(world, "POST /api/tenants/:tenant/connections/:id/secret"),
  ).toEqual([{ credential: "lin_secret", destinations: ["api.linear.app"] }]);
  expect(sentTo(world, say)).toEqual([
    { prompt: "Connect Linear" },
    { prompt: "Credential for linear is now saved. Please continue." },
  ]);
  expect(JSON.stringify(world.registries[sharedTenant].sessions)).not.toContain(
    "lin_secret",
  );
  await expect(page.locator("body")).not.toContainText("lin_secret");
});

test("a webhook's secret is shown once, to its Requester alone", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(
    duty({
      status: "draft",
      definition: {
        ...duty().definition,
        title: "New papers",
        trigger: { trigger_kind: "webhook", trigger_config: {} },
      },
    }),
  );
  const [waiting] = world.shelves[sharedId].duties;
  world.configure = () => [
    {
      card: {
        kind: "issue_webhook_secret",
        duty_id: waiting.id,
        workspace_id: sharedId,
      },
    },
  ];
  await page.goto(opened);
  await ask(page, "Set up the webhook");
  const card = panel(page).getByRole("region", {
    name: 'Webhook signing secret for "New papers"',
  });
  await card.getByRole("button", { name: /^Review, enable/ }).click();
  const enable = page.getByRole("dialog", { name: 'Enable "New papers"' });
  await enable
    .getByRole("button", { name: "Enable Duty", exact: true })
    .click();
  const secret = page
    .getByRole("dialog", { name: "Configure webhook sender" })
    .getByRole("textbox", { name: "Webhook signing secret" });
  await expect(secret).toHaveValue(/^secret-/);
  // News of the Duty, enabled by now, does not take the secret away.
  await catchUp(page);
  await expect(secret).toHaveValue(/^secret-/);
  await page.keyboard.press("Escape");
  await expect(secret).toBeHidden();
  await expect(card).toContainText("its secret was revealed");

  signInAs(world, administrator);
  await page.reload();
  await expect(card).toContainText("Only Aki (the Requester)");
  await expect(card.getByRole("button")).toHaveCount(0);
});

test.describe("deleting for good", () => {
  test.use({ start: "furnished" });

  test("is the person's own act, with the name typed out", async ({
    page,
    world,
  }) => {
    world.configure = () => [
      {
        card: {
          kind: "confirm_purge",
          target_kind: "workspace",
          target_id: restrictedId,
          // What the Configurator calls it does not decide what is deleted.
          label: "Old drafts",
        },
      },
    ];
    await page.goto(opened);
    await ask(page, "Delete the old drafts");
    const card = panel(page).getByRole("region", {
      name: 'Delete Workspace "Peer review"',
    });
    await card.getByRole("button", { name: "Delete Workspace…" }).click();
    const confirm = page.getByRole("dialog", { name: "Delete Peer review" });
    const remove = confirm.getByRole("button", { name: "Permanently delete" });
    await expect(remove).toBeDisabled();
    await confirm
      .getByLabel("Enter the Workspace name to confirm deletion")
      .fill("Peer review");
    await remove.click();
    await expect(confirm).toBeHidden();
    await expect(panel(page)).toContainText(
      '"Old drafts" has already been deleted or is no longer accessible.',
    );
    expect(world.workspaces.map(({ id }) => id)).not.toContain(restrictedId);
  });
});

test.describe("a Tenant where nothing can think yet", () => {
  test.use({ start: "personal" });

  const home = `/t/${personalTenant}/registry?configurator=new`;
  const setup = (page: Page) =>
    panel(page).getByRole("region", {
      name: "Connect an account to use the Configurator",
    });
  test.beforeEach(({ world }) => {
    Object.assign(world.registries[personalTenant], {
      connections: [],
      models: [],
      agents: [],
      profiles: [],
    });
  });

  test("connects its first account in the panel with nothing but a key", async ({
    page,
    world,
  }) => {
    await page.goto(home);
    const card = setup(page);
    await expect(panel(page)).toContainText(
      "Connect an account above to use the Configurator.",
    );
    // External Agents never run the Configurator, so none is offered.
    await expect(card.getByRole("radio")).toHaveCount(2);
    await expect(
      card.getByRole("radio", { name: /^ChatGPT Plan/ }),
    ).toBeChecked();
    // What was written before stays while the account is connected.
    await prompt(page).fill("Make me an Agent");
    await card.getByRole("radio", { name: /^API key/ }).check();
    await expect(
      card.getByRole("group", { name: "Provider" }).getByRole("radio"),
    ).toHaveCount(3);
    await expect(card.getByLabel("Model ID")).toHaveCount(0);
    await card.getByLabel("Anthropic API key").fill("sk-first");
    await card.getByRole("button", { name: "Save & continue" }).click();
    await expect(card).toHaveCount(0);
    await expect(engineOf(page)).toHaveText(
      "Claude Opus 5.6 · Anthropic API key",
    );
    await expect(prompt(page)).toHaveValue("Make me an Agent");
    await prompt(page).press("Enter");
    await expect(panel(page).getByRole("log")).toContainText(
      "Nothing to change.",
    );
    expect(world.registries[personalTenant].models).toEqual([]);
  });

  test("a ChatGPT Plan that is connected elsewhere opens the prompt by itself", async ({
    page,
    world,
  }) => {
    await page.goto(home);
    await expect(
      setup(page).getByRole("button", { name: "Connect ChatGPT Plan" }),
    ).toBeVisible();
    world.registries[personalTenant].plan = { state: "active", revision: 1 };
    await catchUp(page);
    await expect(setup(page)).toHaveCount(0);
    await expect(engineOf(page)).toHaveText("GPT-6.3 Astra · ChatGPT Plan");
  });

  test.describe("with OpenRouter", () => {
    // The tests run at 127.0.0.1, where OpenRouter sends no browser back to.
    test.use({ leavesFor: "localhost" });

    test("signs in only where the browser can come back", async ({
      page,
      world,
      baseURL,
    }) => {
      await page.goto(home);
      await expect(
        setup(page).getByRole("radio", { name: /^OpenRouter/ }),
      ).toHaveCount(0);

      const { port } = new URL(baseURL!);
      await page.goto(`http://localhost:${port}${home}`);
      const card = setup(page);
      await card.getByRole("radio", { name: /^OpenRouter/ }).check();
      await card.getByRole("button", { name: "Connect OpenRouter" }).click();
      await expect(
        card.getByRole("link", { name: "Approve on OpenRouter" }),
      ).toHaveAttribute("href", "https://service.example.test/authorize");
      const own = world.registries[personalTenant];
      expect(own.connections).toHaveLength(1);
      // Starting over leaves nothing behind.
      await card.getByRole("button", { name: "Start over" }).click();
      await expect.poll(() => own.connections.length).toBe(1);
      await card.getByRole("button", { name: "Cancel" }).click();
      await expect.poll(() => own.connections.length).toBe(0);
      await card.getByRole("button", { name: "Connect OpenRouter" }).click();
      await expect.poll(() => own.connections.length).toBe(1);
      own.connections[0].state = "active";
      await catchUp(page);
      await expect(card).toHaveCount(0);
      await expect(engineOf(page)).toHaveText("Claude Opus 5.6 · OpenRouter");
    });
  });
});

/** Every route of the Configurator that the page has asked for. */
const asked = (world: World) =>
  [...world.reads.keys(), ...world.requests.map(({ route }) => route)].filter(
    (route) => route.includes("/configurator/"),
  );
const button = (page: Page) =>
  page.getByRole("button", { name: "Tenant Configurator" });

test("the panel opens and closes on the Registry", async ({ page }) => {
  await page.goto(`${registry}?kind=skills&item=${uuid(1)}`);
  await button(page).click();
  await expect(prompt(page)).toBeFocused();
  await expect(page).toHaveURL(/configurator=/);
  await panel(page).getByRole("button", { name: "Close" }).click();
  await expect(panel(page)).toHaveCount(0);
  await expect(page).not.toHaveURL(/configurator/);
  await page.keyboard.press("c");
  await expect(prompt(page)).toBeFocused();
  // In the prompt, the same letter is a letter.
  await prompt(page).pressSequentially("c");
  await expect(prompt(page)).toHaveValue("c");
  await prompt(page).press("Escape");
  await expect(panel(page)).toHaveCount(0);
  await expect(page).not.toHaveURL(/configurator/);
  // What the Registry shows stays as it was.
  await expect(page).toHaveURL(/kind=skills/);
  await expect(page).toHaveURL(new RegExp(`item=${uuid(1)}`));
});

for (const name of ["Tasks", "Library"])
  test(`leaving the Registry for ${name} closes the panel`, async ({
    page,
  }) => {
    await page.goto(opened);
    await expect(panel(page)).toBeVisible();
    await page
      .getByRole("navigation", { name: "Primary navigation" })
      .getByRole("link", { name, exact: true })
      .click();
    await expect(page.locator("#main h1")).toHaveText(name);
    await expect(panel(page)).toHaveCount(0);
    await expect(button(page)).toHaveCount(0);
    await expect(page).not.toHaveURL(/configurator/);
  });

for (const [name, address] of Object.entries({
  "the Tasks": `/w/${sharedId}/tasks`,
  "one Task": `/w/${sharedId}/tasks/${taskId}`,
  "the Tasks with a session in the address": `/w/${sharedId}/tasks?configurator=new`,
  "one Task with a session in the address": `/w/${sharedId}/tasks/${taskId}?configurator=new`,
  "the Inbox": "/inbox?configurator=new",
  Duties: `/w/${sharedId}/duties?configurator=new`,
  "the Library": `/w/${sharedId}/library?configurator=new`,
  Monitoring: `/w/${sharedId}/monitoring?configurator=new`,
  Spending: `/t/${sharedTenant}/spending?configurator=new`,
  Settings: `/t/${sharedTenant}/settings?configurator=new`,
}))
  test(`${name}: no Configurator`, async ({ page, world }) => {
    busyTask(world);
    await page.goto(address);
    await expect(page.locator("#main h1")).toBeVisible();
    await expect(button(page)).toHaveCount(0);
    await page.keyboard.press("c");
    // The finder opens after the letter had its chance to open the panel.
    await page.keyboard.press("ControlOrMeta+k");
    await expect(page.getByRole("dialog")).toBeVisible();
    await expect(panel(page)).toHaveCount(0);
    // The Settings hold the Model of the Configurator, and no session of it.
    expect(asked(world)).toEqual(
      name === "Settings"
        ? ["GET /api/tenants/:tenant/configurator/status"]
        : [],
    );
  });

test("⌘K on a Task opens the Configurator on the Registry", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(`/w/${sharedId}/tasks/${taskId}`);
  await expect(page.locator("#main h1")).toBeVisible();
  // The panel settles on the latest session, so "latest" is only passed by.
  const visited: string[] = [];
  page.on("framenavigated", (frame) => visited.push(frame.url()));
  await page.keyboard.press("ControlOrMeta+k");
  await page
    .getByRole("dialog")
    .getByRole("link", { name: "Tenant Configurator" })
    .click();
  await expect(page.locator("#main h1")).toHaveText("Registry");
  await expect(panel(page)).toBeVisible();
  expect(
    visited.some((url) => url.endsWith(`${registry}?configurator=latest`)),
  ).toBe(true);
});

test("a Member has no Configurator", async ({ page, world }) => {
  signInAs(world, member);
  await page.goto(opened);
  await expect(page.locator("#main h1")).toHaveText("Registry");
  await expect(
    page.getByRole("button", { name: "Tenant Configurator" }),
  ).toHaveCount(0);
  await page.keyboard.press("c");
  await expect(panel(page)).toHaveCount(0);
  expect(
    [...world.reads.keys()].filter((route) => route.includes("configurator")),
  ).toEqual([]);
});

test("an earlier session can be opened again", async ({ page, world }) => {
  world.configure = (text) => [{ say: `Heard: ${text}` }];
  await page.goto(opened);
  await ask(page, "First thing");
  const log = panel(page).getByRole("log");
  await expect(log).toContainText("Heard: First thing");
  const sessions = panel(page).getByRole("button", { name: /^Sessions:/ });
  await sessions.click();
  await page.getByRole("button", { name: "New session", exact: true }).click();
  await expect(log).toContainText("Configure your Tenant conversationally");
  await sessions.click();
  await page.getByRole("button", { name: /^First thing/ }).click();
  await expect(log).toContainText("Heard: First thing");
});
