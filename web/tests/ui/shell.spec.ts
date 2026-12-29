import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import {
  collection,
  consent,
  duty,
  file,
  note,
  operation,
  personalId,
  plugin,
  record,
  script,
  sharedId,
  skill,
  detail,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";
import type { World } from "../workspace-server.ts";

const home = `/w/${sharedId}/tasks`;
/** The open screen's own heading; the card shown while signing in has one too. */
const heading = (page: Page) => page.locator("#main h1");

/** At least one of everything a Workspace can show. */
function furnish(world: World) {
  const shelf = busyTask(world);
  shelf.approvals.push(consent(), operation());
  shelf.notes.push(note());
  shelf.files.push(file());
  shelf.duties.push(duty({ status: "enabled" }));
  shelf.collections.push(collection());
  shelf.records.push(record());
  shelf.scripts.push(script());
  shelf.skills.push(skill());
  shelf.plugins.push(plugin());
}
const screens = [
  "tasks",
  "tasks?new=true",
  `tasks/${taskId}`,
  `tasks/${taskId}?view=board`,
  `tasks/${taskId}?view=artifacts`,
  `tasks/${taskId}?view=candidates`,
  `tasks/${taskId}?view=runs`,
  "approvals",
  "memory",
  "files",
  "duties",
  "collections",
  "collections/papers",
  "scripts",
  "agents",
  "plugins",
  "connections",
  "usage",
  "settings",
];

/** What sticks out sideways, apart from tables and code that scroll. */
const sticksOut = (page: Page) =>
  page.evaluate(() =>
    [...document.querySelectorAll<HTMLElement>("body *")]
      .filter((element) => {
        const style = getComputedStyle(element);
        return (
          element.scrollWidth > element.clientWidth + 1 &&
          style.clipPath === "none" &&
          style.overflowX !== "visible" &&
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
      /^\s*- (button|link|textbox|searchbox|combobox|checkbox|radio|spinbutton|dialog|tab|table|navigation)( \[[^\]]*\])*:?$/.test(
        line,
      ),
    );

for (const screen of screens)
  test(`${screen} fits a phone and names its controls in both languages`, async ({
    page,
    world,
  }) => {
    furnish(world);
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
      await page.goto(`/w/${sharedId}/${screen}`);
      await expect(heading(page)).toBeVisible();
      await expect(page.locator("html")).toHaveAttribute("lang", locale);
      await expect(
        page.getByText(/^(Loading|読み込み中)/).filter({ visible: true }),
      ).toHaveCount(0);
      expect.soft(await sticksOut(page), `${locale} ${width}px`).toEqual([]);
      expect.soft(await nameless(page), `${locale} ${width}px`).toEqual([]);
    }
  });

test("the number keys open the screens, but never while someone types", async ({
  page,
}) => {
  await page.goto(home);
  const rail = page.getByRole("navigation", { name: "Main navigation" });
  await expect(rail.getByRole("link")).toHaveCount(7);
  for (const [index, name] of [
    "Tasks",
    "Approvals",
    "Memory",
    "Files",
    "Duties",
    "Collections",
    "Scripts",
  ].entries()) {
    await page.keyboard.press(String(index + 1));
    await expect(heading(page)).toHaveText(name);
    await expect(rail.getByRole("link", { name })).toHaveAttribute(
      "aria-current",
      "page",
    );
    await expect(page).toHaveTitle(`${name} · Research · Aidash`);
  }
  await page.keyboard.press("3");
  await page.getByRole("searchbox").fill("1");
  await page.keyboard.press("1");
  await expect(page.getByRole("searchbox")).toHaveValue("11");
  await expect(heading(page)).toHaveText("Memory");
  await page.getByRole("button", { name: "New note" }).first().click();
  await page.getByRole("dialog").getByRole("button", { name: "Close" }).focus();
  await page.keyboard.press("1");
  await expect(page.getByRole("dialog")).toBeVisible();
  await expect(page).toHaveURL(/\/memory$/);
});

test("⌘K finds a Task without the mouse", async ({ page, world }) => {
  const shelf = busyTask(world);
  const finished = uuid(21);
  shelf.tasks.push(
    detail({ id: finished, title: "Check the figures", status: "completed" }),
  );
  await page.goto(`/w/${sharedId}/memory`);
  await expect(heading(page)).toBeVisible();
  await page.keyboard.press("ControlOrMeta+k");
  const search = page.getByRole("searchbox", { name: "Find a Task" });
  await expect(search).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(
    page.getByRole("link", { name: "Compare three papers" }),
  ).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(
    page.getByRole("link", { name: "Check the figures" }),
  ).toBeFocused();
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await expect(search).toBeFocused();
  await search.fill("figures");
  await expect(
    page.getByRole("dialog").getByRole("link", { name: "Compare" }),
  ).toHaveCount(0);
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(new RegExp(`/tasks/${finished}`));
  await expect(page).toHaveTitle("Check the figures · Research · Aidash");
});

test("the keyboard skips to the content and returns from a dialog", async ({
  page,
}) => {
  await page.goto(home);
  await expect(heading(page)).toBeVisible();
  await page.keyboard.press("Tab");
  await expect(
    page.getByRole("link", { name: "Skip to content" }),
  ).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.locator("#main")).toBeFocused();

  await page.goto(`/w/${sharedId}/memory`);
  const add = page.getByRole("button", { name: "New note" }).first();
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
  const theme = await root.getAttribute("data-theme");
  const other = theme === "dark" ? "light" : "dark";
  await page.getByRole("button", { name: `Switch to ${other} theme` }).click();
  await expect(root).toHaveAttribute("data-theme", other);
  await page.getByRole("button", { name: "Account settings" }).click();
  await page.getByTestId("language-selector").selectOption("ja-JP");
  await expect(root).toHaveAttribute("lang", "ja-JP");
  await page.reload();
  await expect(root).toHaveAttribute("lang", "ja-JP");
  await expect(root).toHaveAttribute("data-theme", other);
  await expect(heading(page)).toHaveText("タスク");
});

test("a phone reaches every screen from its menu", async ({ page, world }) => {
  busyTask(world);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(home);
  await page.getByRole("button", { name: "Menu" }).click();
  const menu = page.getByRole("dialog");
  for (const name of [
    "Tasks",
    "Approvals",
    "Memory",
    "Files",
    "Duties",
    "Collections",
    "Scripts",
    "Agents and Skills",
    "Plugins",
    "Connections and models",
    "Budget and usage",
    "Workspace",
  ])
    await expect(
      menu.getByRole("link", { name, exact: true }).first(),
    ).toBeVisible();
  await menu.getByRole("link", { name: "Budget and usage" }).click();
  await expect(menu).toBeHidden();
  await expect(heading(page)).toHaveText("Budget and usage");
  await page.getByRole("button", { name: "Menu" }).click();
  await menu.getByRole("link", { name: "Compare three papers" }).click();
  await expect(page).toHaveURL(new RegExp(`/tasks/${taskId}`));
});

test("a lost server is said once, and the screen catches up by itself", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(home);
  const status = page.getByRole("banner").getByRole("status");
  await expect(status).toHaveText("Up to date");
  world.down = true;
  await catchUp(page);
  await expect(status).toHaveText("Reconnecting…");
  // What was there stays readable.
  await expect(
    page.locator("#main").getByRole("link", { name: "Compare three papers" }),
  ).toBeVisible();
  world.shelves[sharedId].tasks[0].title = "Compare four papers";
  world.down = false;
  await catchUp(page);
  await expect(status).toHaveText("Up to date");
  await expect(
    page.locator("#main").getByRole("link", { name: "Compare four papers" }),
  ).toBeVisible();
});

test("a person at work keeps the session, an open page alone does not", async ({
  page,
  world,
}) => {
  await page.goto(home);
  await expect(heading(page)).toHaveText("Tasks");
  await catchUp(page);
  expect(world.activity).toBe(0);
  await page.keyboard.press("3");
  await expect(heading(page)).toHaveText("Memory");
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
  ["Log out on this device", "POST /auth/logout"],
  ["Log out on all devices", "POST /auth/logout-all"],
])
  test(`"${button}" leaves nothing on the screen`, async ({ page, world }) => {
    busyTask(world);
    await page.goto(home);
    await page.getByRole("button", { name: "Account settings" }).click();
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
  await page.goto(`/w/${personalId}/nowhere`);
  await expect(heading(page)).toHaveText("Page not found");
  await page.getByRole("link", { name: "Go to Tasks" }).click();
  await expect(heading(page)).toHaveText("Tasks");
});
