/** How the Runs of a Workspace are doing, and what a person does about it. */
import type { Page } from "@playwright/test";
import {
  firstRun,
  member,
  minutes,
  sharedId,
  taskId,
  thirdRun,
} from "../workspace-data.ts";
import { catchUp, expect, sentTo, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";
import { watchedTask } from "../watched-task.ts";

const address = `/w/${sharedId}/monitoring`;
const read = "GET /api/workspaces/:ws/monitoring";
const historyOf = (run: string) =>
  `/w/${sharedId}/tasks/${taskId}?view=activity&run=${run}`;
const main = (page: Page) => page.locator("#main");
const chart = (page: Page, name: string) =>
  main(page).getByRole("group", { name, exact: true });
/** One of the five panels, by its title. */
const panel = (page: Page, name: string) =>
  main(page)
    .locator("section")
    .filter({
      has: page.getByRole("heading", { level: 2, name, exact: true }),
    });
const alert = (page: Page, name: string) =>
  main(page)
    .getByRole("article")
    .filter({ has: page.getByRole("heading", { name }) });
const history = (page: Page) =>
  page
    .getByRole("complementary")
    .getByRole("region", { name: /^Execution history/ });

test.describe("with Runs that look stuck", () => {
  test.beforeEach(async ({ page, world }) => {
    watchedTask(world);
    await page.goto(address);
    await expect(alert(page, "Tool keeps failing: Critic")).toBeVisible();
  });

  test("shows what is wrong first, then how it came about", async ({
    page,
  }) => {
    await expect(main(page).getByRole("heading", { level: 2 })).toHaveText([
      "Current alerts",
      "Run states over time",
      "Model reply time",
      "Failure rate by tool",
      "Tokens & credits",
    ]);
    await expect(main(page).getByRole("article")).toHaveCount(3);
    const failing = alert(page, "Tool keeps failing: Critic");
    await expect(failing).toContainText("Alert");
    await expect(failing).toContainText(
      "4 tool calls in a row failed. The last one was Bash.",
    );
    await expect(failing).toContainText("Compare three papers");
    await expect(failing).toContainText("Claude Code");
    await expect(failing).toContainText(/for 9m/);
    await expect(alert(page, "Waiting too long: Reader")).toContainText(
      /for 2h/,
    );
    await expect(main(page)).toContainText("Updates every 10 seconds");
    await expect(panel(page, "Tokens & credits")).toContainText(
      "Included in plan: 2 calls · Unknown: 1 call",
    );
  });

  test("an alert opens the execution history of its Run", async ({ page }) => {
    await alert(page, "Tool keeps failing: Critic").getByRole("link").click();
    await expect(page).toHaveURL(historyOf(thirdRun));
    await expect(history(page)).toContainText(
      "Ran the unit tests: failed (exit code 1)",
    );
  });

  test("a peak of any chart opens the Run behind it", async ({ page }) => {
    for (const [name, link, run] of [
      ["Run states over time", /Stalled: 1.*Critic$/, thirdRun],
      ["Model reply time", /Slowest 5%: 2m \d+s.*Critic$/, thirdRun],
      ["Tokens", /Critic$/, thirdRun],
      ["Credits", /Reader$/, null],
    ] as const) {
      await page.goto(address);
      const peak = chart(page, name).getByRole("link", { name: link }).last();
      await expect(peak).toHaveAccessibleName(
        /Open the execution history: Compare three papers, /,
      );
      await peak.click();
      if (run) await expect(page).toHaveURL(historyOf(run));
      await expect(history(page)).toBeVisible();
    }
  });

  test("a tool leads to the last Run in which it failed", async ({ page }) => {
    const rows = panel(page, "Failure rate by tool").getByRole("link");
    await expect(rows.first()).toContainText(/Bash\d+%\d+ of \d+ calls failed/);
    await rows.first().click();
    await expect(page).toHaveURL(/view=activity&run=/);
    await expect(history(page)).toBeVisible();
  });

  test("the periods of a chart are read with the arrow keys", async ({
    page,
  }) => {
    const states = chart(page, "Run states over time");
    const last = states.getByRole("link").last();
    // The Tab key stops once per chart.
    await expect(states.locator("a[tabindex='0']")).toHaveCount(1);
    await last.focus();
    await expect(page.getByText("Running: 3", { exact: true })).toBeVisible();
    await page.keyboard.press("ArrowLeft");
    await expect(last).not.toBeFocused();
    await expect(states.locator("a:focus")).toHaveAccessibleName(/Running: /);
    await page.keyboard.press("Home");
    await expect(states.getByRole("link").first()).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(historyOf(firstRun));
  });

  test("a chart can be read as a table", async ({ page }) => {
    await main(page)
      .getByText("Show as a table: Model reply time", { exact: true })
      .click();
    const table = main(page).getByRole("table");
    await expect(table.getByRole("columnheader")).toHaveText([
      "Period",
      "Median",
      "Slowest 5%",
      "Run",
    ]);
    await expect(table.getByRole("row")).toHaveCount(37);
    await expect(table.getByRole("link").first()).toBeVisible();
  });

  test("looks as far back as a person chooses", async ({ page }) => {
    const span = page.getByRole("group", { name: "Time window" });
    await expect(span.getByRole("button", { name: "6h" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    for (const [label, window] of [
      ["1h", 60],
      ["24h", 1440],
    ] as const) {
      const asked = page.waitForRequest(
        (request) =>
          new URL(request.url()).searchParams.get("window_minutes") ===
          String(window),
      );
      await span.getByRole("button", { name: label }).click();
      await asked;
      // Nothing jumps while the other window is on its way.
      await expect(main(page).getByRole("article")).toHaveCount(3);
    }
  });

  test("has news by itself, and says when it cannot", async ({
    page,
    world,
  }) => {
    const { alerts } = world.shelves[sharedId];
    alerts.push({
      ...alerts[0],
      id: "another",
      kind: "model_reply_overdue",
      run_id: firstRun,
      agent_id: alerts[1].agent_id,
      started_at: minutes(-6),
    });
    await catchUp(page);
    await expect(alert(page, "Model reply overdue: Reader")).toBeVisible();
    world.failing.add(read);
    await catchUp(page);
    await expect(main(page)).toContainText(
      "Couldn't refresh. Showing the last known state.",
    );
    await expect(main(page).getByRole("article")).toHaveCount(4);
  });

  test("a person stops a Run from its alert", async ({ page, world }) => {
    const failing = alert(page, "Tool keeps failing: Critic");
    await failing.getByRole("button", { name: "Stop this Run" }).click();
    await page
      .getByRole("dialog", { name: "Stop Critic?" })
      .getByRole("button", { name: "Stop this Run" })
      .click();
    await expect(failing).toHaveCount(0);
    expect(world.shelves[sharedId].tasks[0].runs[2].phase).toBe("stopped");
    await expect(main(page).getByRole("article")).toHaveCount(2);
  });

  test("a person has a Run done over, and is led to the new one", async ({
    page,
    world,
  }) => {
    await alert(page, "Tool keeps failing: Critic")
      .getByRole("button", { name: "Redo Run" })
      .click();
    await page
      .getByRole("dialog", { name: "Redo Critic?" })
      .getByRole("button", { name: "Redo Run" })
      .click();
    await expect(page).toHaveURL(/view=activity&run=/);
    const { runs } = world.shelves[sharedId].tasks[0];
    expect(runs).toHaveLength(5);
    await expect(page).toHaveURL(historyOf(runs[4].id));
    await expect(history(page)).toBeVisible();
    // The judge is the Task's own; nobody starts it over.
    await page.goto(address);
    await expect(
      alert(page, "No recent progress: Goal Judge").getByRole("button"),
    ).toHaveText(["Stop this Run", "Acknowledge"]);
  });

  test("a person asks the Agent, and marks an alert as seen", async ({
    page,
    world,
  }) => {
    const failing = alert(page, "Tool keeps failing: Critic");
    await failing.getByRole("button", { name: "Ask Agent" }).click();
    const dialog = page.getByRole("dialog", { name: "Ask Critic" });
    const thread = dialog.getByRole("log", { name: "Messages with Critic" });
    await expect(thread).toContainText("Paper 3 has no control group.");
    // The Task is not open here, and its other Runs have their names still.
    await expect(thread).toContainText("@Reader 1 did you check the appendix?");
    const input = dialog.getByRole("textbox", { name: "Message" });
    await expect(input).toHaveAttribute("placeholder", "Message @Critic…");
    await input.fill("What do you need?");
    await input.press("Enter");
    await expect(thread.getByRole("article").last()).toContainText(
      /@Critic.*What do you need\?/,
    );
    await expect(input).toHaveValue("");
    await dialog.getByRole("button", { name: "Close" }).click();
    await expect(dialog).toHaveCount(0);
    expect(
      sentTo(world, "POST /api/workspaces/:ws/tasks/:task/messages"),
    ).toEqual([{ body: "What do you need?", recipient_run_ids: [thirdRun] }]);

    const inbox = page
      .getByRole("navigation", { name: "Primary navigation" })
      .getByRole("link", { name: /^Inbox/ });
    await expect(inbox).toHaveAccessibleName("Inbox: 3 items need attention");
    await failing.getByRole("button", { name: "Acknowledge" }).click();
    await expect(
      failing.getByRole("button", { name: "Acknowledged" }),
    ).toBeDisabled();
    expect(
      sentTo(
        world,
        "POST /api/workspaces/:ws/tasks/:task/runs/:run/alerts/acknowledge",
      ),
    ).toEqual([{ kind: "consecutive_tool_failures" }]);
    await expect(inbox).toHaveAccessibleName("Inbox: 2 items need attention");
    // What still needs a look comes before what was seen.
    await expect(main(page).getByRole("article").last()).toContainText(
      "Tool keeps failing: Critic",
    );
  });
});

test("the Inbox leads an alert to the execution history of its Run", async ({
  page,
  world,
}) => {
  watchedTask(world);
  await page.goto("/inbox");
  const rows = main(page).getByRole("link");
  await expect(rows).toHaveCount(3);
  await expect(rows.last()).toContainText("Run alert");
  await expect(rows.last()).toContainText("Tool keeps failing");
  await rows.last().click();
  await expect(page).toHaveURL(historyOf(thirdRun));
  await expect(history(page)).toBeVisible();
});

test("a Member looks at every alert, and acts on none of others' Tasks", async ({
  page,
  world,
}) => {
  watchedTask(world);
  signInAs(world, member);
  await page.goto(address);
  await expect(main(page).getByRole("article")).toHaveCount(3);
  await expect(main(page).getByRole("article").getByRole("button")).toHaveCount(
    0,
  );
  await page.goto("/inbox");
  await expect(page.getByText("You're all caught up")).toBeVisible();
});

test("a Workspace where nothing ran says so in every panel", async ({
  page,
}) => {
  await page.goto(address);
  for (const text of [
    "Nothing looks wrong right now",
    "State changes are recorded from the introduction of this screen onward. There are none yet.",
    "No model replied in this period.",
    "No tool was called in this period.",
    "Nothing was used in this period.",
  ])
    await expect(main(page).getByText(text, { exact: true })).toBeVisible();
});

test("says since when changes of state are recorded", async ({
  page,
  world,
}) => {
  watchedTask(world).measured.recordedFrom = minutes(-120);
  await page.goto(address);
  const states = panel(page, "Run states over time");
  await expect(states).toContainText(/State changes are recorded since /);
  await page
    .getByRole("group", { name: "Time window" })
    .getByRole("button", { name: "1h" })
    .click();
  await expect(states).not.toContainText("State changes are recorded since");
});

test.describe("on a phone, in Japanese", () => {
  test.use({ viewport: { width: 390, height: 844 } });
  test("everything fits, and an alert opens the history", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    await page.addInitScript(() =>
      localStorage.setItem("aidash-locale", "ja-JP"),
    );
    await page.goto(address);
    await expect(main(page).getByRole("heading", { level: 2 })).toHaveText([
      "いま起きている異常",
      "Run の状態の推移",
      "モデルの返答時間",
      "ツール別の失敗率",
      "トークンとクレジットの消費",
    ]);
    await expect(main(page).getByRole("article").first()).toContainText(
      "ツールの呼び出しが 4 回続けて失敗しました。最後は Bash です。",
    );
    await expect(
      main(page).getByRole("article").first().getByRole("button"),
    ).toHaveText([
      "この Run だけ止める",
      "やり直す",
      "本人に聞く",
      "確認済みにする",
    ]);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBeLessThanOrEqual(390);
    await main(page).getByRole("article").first().getByRole("link").click();
    await expect(page.getByRole("dialog")).toContainText(
      "papers/paper-1.pdf を読み込み中",
    );
  });
});
