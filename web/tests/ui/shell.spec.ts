/** The frame around every screen: rail, header, finder, menus and keys. */
import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import { invitationToken, restrictedId } from "../furnished-world.ts";
import {
  detail,
  personalId,
  sharedId,
  sharedTenant,
  skill,
  task,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";

const work = `/w/${sharedId}`;
const setup = `/t/${sharedTenant}`;
const home = `${work}/tasks`;
/** The open screen's own heading; the card shown before it has one too. */
const heading = (page: Page) => page.locator("#main h1");
const rail = (page: Page) =>
  page.getByRole("navigation", { name: "Primary navigation" });

test.describe("every address", () => {
  test.use({ start: "furnished" });
  const addresses = {
    "the Inbox": "/inbox",
    Tasks: `${work}/tasks`,
    "a new Task": `${work}/tasks?new=true`,
    "the conversation of a Task": `${work}/tasks/${taskId}`,
    "the activity of a Task": `${work}/tasks/${taskId}?view=activity`,
    Duties: `${work}/duties`,
    Files: `${work}/library`,
    Memory: `${work}/library?kind=memory`,
    Collections: `${work}/library?kind=collections`,
    Monitoring: `${work}/monitoring`,
    "one Collection": `${work}/library/collections/papers`,
    "the whole Registry": `${setup}/registry`,
    Agents: `${setup}/registry?kind=agents`,
    Connections: `${setup}/registry?kind=connections&item=${uuid(43)}`,
    Spending: `${setup}/spending?workspace=${sharedId}`,
    Settings: `${setup}/settings?workspace=${restrictedId}`,
    "the Tenant Configurator": `${setup}/registry?configurator=latest`,
    "a Workspace to join": `/w/${restrictedId}/tasks`,
    "an invitation": `/invitations/${invitationToken}`,
    "an address of nothing": `${work}/nowhere`,
  };

  /**
   * What sticks out sideways, apart from tables and code that scroll, and
   * from strips that fade out where they go on.
   */
  const sticksOut = (page: Page) =>
    page.evaluate(() =>
      [...document.querySelectorAll<HTMLElement>("body *")]
        .filter((element) => {
          const style = getComputedStyle(element);
          return (
            element.scrollWidth > element.clientWidth + 1 &&
            style.clipPath === "none" &&
            style.overflowX !== "visible" &&
            style.maskImage === "none" &&
            style.textOverflow !== "ellipsis" &&
            !element.matches("pre, input, textarea, select, :has(> table)")
          );
        })
        .map((element) => element.outerHTML.slice(0, 160)),
    );
  /** Controls that a screen reader would announce without a name. */
  const nameless = async (page: Page) =>
    (await page.locator("body").ariaSnapshot())
      .split("\n")
      .filter((line) =>
        /^\s*- (button|link|textbox|searchbox|combobox|checkbox|radio|slider|spinbutton|dialog|tab|table|navigation)( \[[^\]]*\])*:?$/.test(
          line,
        ),
      );

  for (const [name, address] of Object.entries(addresses))
    test(`${name}: fits a phone and names its controls in both languages`, async ({
      page,
    }) => {
      for (const [locale, width] of [
        ["en-US", 390],
        ["ja-JP", 390],
        ["ja-JP", 1280],
      ] as const) {
        await page.setViewportSize({ width, height: 844 });
        await page.addInitScript(
          (language) => localStorage.setItem("aidash-locale", language),
          locale,
        );
        await page.goto(address);
        await expect(page.locator("main h1")).toHaveCount(1);
        await expect(page.locator("html")).toHaveAttribute("lang", locale);
        await expect(
          page.getByText(/^(Loading|読み込み中)/).filter({ visible: true }),
        ).toHaveCount(0);
        const where = `${locale} ${width}px`;
        expect.soft(await sticksOut(page), where).toEqual([]);
        expect.soft(await nameless(page), where).toEqual([]);
      }
    });
});

test("eight screens in two groups, each with a key, never while someone types", async ({
  page,
}) => {
  await page.goto(home);
  await expect(rail(page).getByRole("link")).toHaveCount(8);
  await expect(rail(page).getByRole("paragraph")).toHaveText([
    "Research",
    "Kestrel Lab",
  ]);
  for (const [index, [name, title]] of [
    ["Inbox", "Inbox · Aidash"],
    ["Tasks", "Tasks · Research · Aidash"],
    ["Duties", "Duties · Research · Aidash"],
    ["Library", "Library · Research · Aidash"],
    ["Monitoring", "Monitoring · Research · Aidash"],
    ["Registry", "Registry · Kestrel Lab · Aidash"],
    ["Spending", "Spending · Kestrel Lab · Aidash"],
    ["Settings", "Settings · Kestrel Lab · Aidash"],
  ].entries()) {
    await page.keyboard.press(String(index + 1));
    await expect(heading(page)).toHaveText(name);
    await expect(rail(page).getByRole("link", { name })).toHaveAttribute(
      "aria-current",
      "page",
    );
    await expect(page).toHaveTitle(title);
  }

  await page.keyboard.press("4");
  await page.getByRole("button", { name: "Memory", exact: true }).click();
  const search = page.getByRole("searchbox");
  await search.fill("1");
  await page.keyboard.press("1");
  await expect(search).toHaveValue("11");
  await expect(heading(page)).toHaveText("Library");
  await page.getByRole("button", { name: "Create note" }).first().click();
  await page.getByRole("dialog").getByRole("button", { name: "Close" }).focus();
  await page.keyboard.press("1");
  await expect(page.getByRole("dialog")).toBeVisible();
  await expect(page).toHaveURL(/\/library\?kind=memory$/);
});

test("the rail says its names where there is room, and keeps them elsewhere", async ({
  page,
}) => {
  await page.goto(home);
  const width = async () => (await rail(page).boundingBox())?.width ?? 0;
  const label = rail(page).getByText("Spending", { exact: true });
  await expect(rail(page).getByText("Kestrel Lab")).toBeVisible();
  expect(await width()).toBeGreaterThan(150);
  await page.setViewportSize({ width: 1000, height: 800 });
  await expect(rail(page).getByText("Kestrel Lab")).toBeHidden();
  expect(await width()).toBeLessThan(60);
  await rail(page).getByRole("link", { name: "Spending" }).hover();
  await expect(page.getByRole("tooltip")).toHaveText(/Spending · Kestrel Lab/);
  await expect(label).toHaveCount(1);
});

test.describe("one person with one Workspace", () => {
  test.use({ start: "personal" });

  test("sees no switcher, no kinds and no names of places", async ({
    page,
  }) => {
    await page.goto("/");
    await expect(page).toHaveURL(`/w/${personalId}/tasks`);
    await expect(page).toHaveTitle("Tasks · Aidash");
    await expect(rail(page).getByRole("paragraph")).toHaveText([
      "Workspace",
      "Admin",
    ]);
    await expect(
      page.getByRole("button", { name: /^Change Workspace/ }),
    ).toHaveCount(0);
    for (const screen of ["Registry", "Spending", "Settings"]) {
      await rail(page).getByRole("link", { name: screen }).click();
      await expect(heading(page)).toHaveText(screen);
      await expect(page.locator("main").getByRole("heading")).not.toHaveText([
        /Aki/,
      ]);
      await expect(
        page.locator("main").getByText(/Members|Personal Tenant/),
      ).toHaveCount(0);
    }
    // The way to other people is one entry of the account menu.
    await page.getByRole("button", { name: "Account" }).click();
    await expect(
      page.getByRole("button", { name: "Collaborate with a team" }),
    ).toBeVisible();
  });
});

test("⌘K finds Tasks, screens and Registry items everywhere", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  const finished = uuid(21);
  shelf.tasks.push(
    detail({ id: finished, title: "Check the figures", status: "completed" }),
  );
  world.shelves[personalId].tasks.push({
    ...task({ id: uuid(23), title: "Plan my holiday" }),
    workspace_id: personalId,
    goals: [],
    runs: [],
  });
  world.registries[sharedTenant].skills.push(skill());
  await page.goto(`${work}/library?kind=memory`);
  await expect(heading(page)).toBeVisible();
  await page.keyboard.press("ControlOrMeta+k");
  const finder = page.getByRole("dialog");
  const search = finder.getByRole("searchbox", {
    name: "Search Tasks, views, or Agents",
  });
  const part = (name: string) => finder.getByRole("group", { name });
  await expect(search).toBeFocused();
  // Before anything is typed: what is open here, and every screen.
  await expect(part("Active Tasks").getByRole("link")).toHaveText([
    "Compare three papers",
  ]);
  await expect(part("Views").getByRole("link")).toHaveCount(10);
  await page.keyboard.press("ArrowDown");
  await expect(
    finder.getByRole("link", { name: "Compare three papers" }),
  ).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(finder.getByRole("link", { name: "New Task" })).toBeFocused();
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await expect(search).toBeFocused();

  // A Task of another Workspace says where it is.
  await search.fill("holiday");
  await expect(part("Active Tasks").getByRole("link")).toHaveText([
    "Plan my holidayAki",
  ]);
  // An item of the Registry opens where it stands.
  await search.fill("cite");
  await part("Registry")
    .getByRole("link", { name: /^cite-sources/ })
    .click();
  await expect(finder).toBeHidden();
  await expect(page).toHaveURL(
    `${setup}/registry?kind=skills&item=${skill().id}`,
  );
  await expect(
    page.getByRole("button", { name: "cite-sources", exact: true }),
  ).toHaveAttribute("aria-expanded", "true");

  await page.keyboard.press("ControlOrMeta+k");
  await search.fill("figures");
  await expect(part("Active Tasks")).toHaveCount(0);
  await expect(part("Completed Tasks").getByRole("link")).toHaveCount(1);
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(new RegExp(`/tasks/${finished}`));
  await expect(page).toHaveTitle("Check the figures · Research · Aidash");

  await page.keyboard.press("ControlOrMeta+k");
  await search.fill("no such thing");
  await expect(finder.getByRole("status")).toHaveText(
    "No matching results. Try broadening your search.",
  );
});

test("the keyboard skips to the content and returns from a dialog", async ({
  page,
}) => {
  await page.goto(`${work}/duties`);
  await expect(heading(page)).toBeVisible();
  await page.keyboard.press("Tab");
  await expect(
    page.getByRole("link", { name: "Skip to main content" }),
  ).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.locator("#main")).toBeFocused();

  await page.goto(`${work}/library?kind=memory`);
  const add = page.getByRole("button", { name: "Create note" }).first();
  await add.focus();
  await page.keyboard.press("Enter");
  const dialog = page.getByRole("dialog");
  await expect(dialog).toBeVisible();
  // Focus stays inside however often Tab goes round.
  for (let step = 0; step < 12; step += 1) {
    await page.keyboard.press("Tab");
    await expect(dialog.locator(":focus")).toHaveCount(1);
  }
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(add).toBeFocused();
});

test("theme and language hold after a reload", async ({ page }) => {
  await page.goto(home);
  const root = page.locator("html");
  await page.getByRole("button", { name: "Account" }).click();
  const theme = (name: string) => page.getByRole("radio", { name });
  await theme("Light").check();
  await expect(root).toHaveAttribute("data-theme", "light");
  await theme("Dark").check();
  await expect(root).toHaveAttribute("data-theme", "dark");
  await theme("Light").check();
  await page.getByTestId("language-selector").selectOption("ja-JP");
  await expect(root).toHaveAttribute("lang", "ja-JP");
  await page.reload();
  await expect(root).toHaveAttribute("lang", "ja-JP");
  await expect(root).toHaveAttribute("data-theme", "light");
  await expect(heading(page)).toHaveText("タスク");
});

test("a phone reaches every screen and place from its menu", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(home);
  await page.getByRole("button", { name: "Open menu" }).click();
  const menu = page.getByRole("dialog", { name: "Open menu" });
  await expect(menu.getByRole("navigation").getByRole("link")).toHaveText([
    "Inbox",
    "Tasks",
    "Duties",
    "Library",
    "Monitoring",
    "Registry",
    "Spending",
    "Settings",
  ]);
  await expect(menu.getByRole("link", { name: "New Task" })).toBeVisible();
  await expect(
    menu.getByRole("button", { name: "Sign out of this device" }),
  ).toBeVisible();
  await menu.getByRole("link", { name: "Spending" }).click();
  await expect(menu).toBeHidden();
  await expect(heading(page)).toHaveText("Spending");
  await page.getByRole("button", { name: "Open menu" }).click();
  await menu
    .getByRole("group", { name: "Aki" })
    .getByRole("link", { name: "Aki" })
    .click();
  await expect(page).toHaveURL(`/w/${personalId}/tasks`);
  await expect(menu).toBeHidden();
});

test("a lost server is said once, and the screen catches up by itself", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(home);
  const status = page.getByRole("banner").getByRole("status");
  const row = (name: string) =>
    page.locator("#main").getByRole("link", { name });
  await expect(row("Compare three papers")).toBeVisible();
  // Nothing says that everything is as it should be.
  await expect(status).toBeEmpty();
  world.down = true;
  await catchUp(page);
  await expect(status).toHaveText("Reconnecting…");
  // What was there stays readable.
  await expect(row("Compare three papers")).toBeVisible();
  world.shelves[sharedId].tasks[0].title = "Compare four papers";
  world.down = false;
  await catchUp(page);
  await expect(status).toBeEmpty();
  await expect(row("Compare four papers")).toBeVisible();
});

test("a person at work keeps the session, an open page alone does not", async ({
  page,
  world,
}) => {
  await page.goto(home);
  await expect(heading(page)).toHaveText("Tasks");
  await catchUp(page);
  expect(world.activity).toBe(0);
  await page.keyboard.press("6");
  await expect(heading(page)).toHaveText("Registry");
  await expect.poll(() => world.activity).toBe(1);
  // One report covers the next seconds, however much somebody types.
  await page.getByRole("searchbox").pressSequentially("papers");
  await page.clock.runFor(14_000);
  await heading(page).click();
  expect(world.activity).toBe(1);
  await page.clock.runFor(1_000);
  await heading(page).click();
  await expect.poll(() => world.activity).toBe(2);
});

for (const [button, route] of [
  ["Sign out of this device", "POST /auth/logout"],
  ["Sign out of all devices", "POST /auth/logout-all"],
])
  test(`"${button}" leaves nothing on the screen`, async ({ page, world }) => {
    busyTask(world);
    await page.goto(home);
    await page.getByRole("button", { name: "Account" }).click();
    await page.getByRole("button", { name: button }).click();
    await expect(
      page.getByRole("heading", { name: "Sign in to Aidash" }),
    ).toBeVisible();
    await expect(page.locator("body")).not.toContainText(
      "Compare three papers",
    );
    expect(world.session).toBeNull();
    expect(world.requests.map((request) => request.route)).toEqual([route]);
  });

test("an address that leads nowhere says so and offers a way on", async ({
  page,
}) => {
  for (const [address, frame] of [
    [`/w/${personalId}/nowhere`, 1],
    // These screens are parts of others now, and nothing pretends otherwise.
    [`${work}/approvals`, 1],
    [`${setup}/configurator`, 1],
    ["/nowhere", 0],
  ] as const) {
    await page.goto(address);
    await expect(page.locator("main h1")).toHaveText("Page not found");
    await expect(rail(page)).toHaveCount(frame);
  }
  await page.getByRole("link", { name: "Back to Tasks" }).click();
  await expect(heading(page)).toHaveText("Tasks");
});
