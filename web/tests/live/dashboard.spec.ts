import { expect, test, type Page } from "@playwright/test";
import { installBearerDashboard } from "../auth-fixture.ts";
import { goal, home } from "./goal.ts";

const main = (page: Page) => page.locator("#main");
const pane = (page: Page) =>
  page.getByRole("complementary", { name: "Goal, outcomes & usage" });
const open = async (page: Page, screen: string) => {
  await page
    .getByRole("navigation", { name: "Primary navigation" })
    .getByRole("link", { name: screen })
    .click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(screen);
};
/** Opens one of the three kinds that the Library keeps. */
const openLibrary = async (page: Page, kind: string) => {
  await open(page, "Library");
  await main(page).getByRole("button", { name: kind, exact: true }).click();
};

test.beforeEach(async ({ page }) => {
  const token = process.env.AIDASH_E2E_TOKEN;
  if (!token) throw new Error("AIDASH_E2E_TOKEN is required");
  await installBearerDashboard(page, token);
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  await page.goto(home);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Tasks");
});

// scripts/golden_path.py runs this one after the Task has ended.
test(
  "a met Goal leaves its Deliverable, and every screen opens",
  { tag: "@golden-path" },
  async ({ page }) => {
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    await page.getByRole("button", { name: /^Completed/ }).click();
    await main(page).getByRole("link", { name: goal.title }).first().click();
    await expect(pane(page)).toContainText(goal.request);
    await expect(
      page.getByText("Task completed — Goal verified").first(),
    ).toBeVisible();
    await pane(page)
      .getByRole("region", { name: "Deliverables & Artifacts" })
      .getByRole("button", { name: / v\d+/ })
      .first()
      .click();
    const viewer = page.getByRole("dialog");
    const download = page.waitForEvent("download");
    await viewer.getByRole("button", { name: "Download" }).click();
    expect(await (await download).failure()).toBeNull();
    await page.keyboard.press("Escape");
    await page.getByRole("tab", { name: "Activity" }).click();
    await expect(
      page.getByRole("slider", { name: "Timeline position" }),
    ).toBeVisible();
    for (const screen of ["Inbox", "Duties"]) await open(page, screen);
    for (const kind of ["Files", "Memory", "Collections"])
      await openLibrary(page, kind);
    for (const screen of ["Registry", "Spending", "Settings"])
      await open(page, screen);
    await page.screenshot({
      path: "../private/dashboard-overview.png",
      fullPage: true,
    });
    expect(errors).toEqual([]);
  },
);

test("a request starts a shared Task at once, and stopping ends it", async ({
  page,
}) => {
  await page.getByRole("link", { name: "New Task" }).click();
  const form = page.getByRole("form", { name: "New Task" });
  const title = `Browser check ${Date.now()}`;
  await form.getByLabel("Describe your Goal").fill(title);
  await form.getByRole("button", { name: "Launch Task" }).click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText(title);
  await expect(page.getByRole("log", { name: "Conversation" })).toContainText(
    "Initial request (Goal rev 1)",
  );
  await page.getByRole("tab", { name: "Activity" }).click();
  await page.getByRole("button", { name: "Runs", exact: true }).click();
  await expect(main(page).getByRole("article")).toHaveCount(3);
  await page.getByRole("button", { name: "Stop Task" }).click();
  await page
    .getByRole("dialog", { name: "Stop this Task?" })
    .getByRole("button", { name: "Stop Task" })
    .click();
  await expect(pane(page)).toContainText(
    "closed without an accepted Deliverable",
  );
});

test("a note is written, found, changed and deleted", async ({ page }) => {
  const title = `Browser note ${Date.now()}`;
  await openLibrary(page, "Memory");
  await page.getByRole("button", { name: "Create note" }).first().click();
  const form = page.getByRole("dialog");
  const body = form.getByLabel("Content", { exact: true });
  await form.getByLabel("Title").fill(title);
  await body.fill("The archive closes at 17:00.");
  await form.getByRole("button", { name: "Save note" }).click();
  await expect(form).toBeHidden();
  await page
    .getByRole("searchbox", { name: "Search Memory notes" })
    .fill(title);
  await page.getByRole("button", { name: `Edit ${title}` }).click();
  await body.fill("The archive closes at 18:00.");
  await form.getByRole("button", { name: "Save note" }).click();
  await expect(form).toBeHidden();
  await expect(main(page)).toContainText("The archive closes at 18:00.");
  await page.getByRole("button", { name: `Delete ${title}` }).click();
  await form.getByRole("button", { name: "Delete note" }).click();
  await expect(main(page)).not.toContainText(title);
});

test("a Record keeps the version it was saved on", async ({ page }) => {
  const slug = `browser-papers-${Date.now()}`;
  await openLibrary(page, "Collections");
  await page.getByRole("button", { name: "Create Collection" }).first().click();
  const form = page.getByRole("dialog");
  await form.getByLabel("Display name", { exact: true }).fill("Browser papers");
  await form.getByLabel("Slug").fill(slug);
  await form.getByRole("button", { name: "Create Collection" }).click();
  await expect(page).toHaveURL(new RegExp(`/collections/${slug}$`));
  await page.getByRole("button", { name: "Add Record" }).first().click();
  const data = form.getByLabel("Payload (JSON)");
  await data.fill('{ "title": "Paper 1" }');
  await form.getByRole("button", { name: "Save" }).click();
  await expect(form).toBeHidden();
  await page.getByRole("button", { name: "Inspect: Paper 1" }).click();
  await data.fill('{ "title": "Paper 1", "year": 2026 }');
  await form.getByRole("button", { name: "Save" }).click();
  await expect(form).toBeHidden();
  await expect(
    page.getByRole("row").filter({ hasText: "Paper 1" }),
  ).toContainText("2026");
});
