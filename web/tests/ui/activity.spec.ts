/** What the Runs of a Task do: a graph, live or replayed, and a list. */
import type { Page } from "@playwright/test";
import { busyTask, endTask } from "../busy-task.ts";
import { crowdedTask } from "../crowded-task.ts";
import {
  artifact,
  consent,
  detail,
  judgeRun,
  message,
  minutes,
  run,
  secondRun,
  sharedId,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";

const address = `/w/${sharedId}/tasks/${taskId}?view=activity`;
const graph = (page: Page) =>
  page.getByRole("group", { name: "Task activity graph" });
const node = (page: Page, name: string | RegExp) =>
  graph(page).getByRole("button", { name });
const playback = (page: Page) =>
  page.getByRole("group", { name: "Timeline controls" });
const control = (page: Page, name: string) =>
  playback(page).getByRole("button", { name, exact: true });
const seek = (page: Page) =>
  page.getByRole("slider", { name: "Timeline position" });
const position = async (page: Page) => Number(await seek(page).inputValue());
const details = (page: Page) => page.getByRole("complementary");
const showRuns = (page: Page) =>
  page
    .getByRole("group", { name: "Show as" })
    .getByRole("button", { name: "Runs" })
    .click();

test.describe("the graph of an open Task", () => {
  test.beforeEach(async ({ page, world }) => {
    busyTask(world);
    await page.goto(address);
    await expect(node(page, /^Reader 1/)).toBeVisible();
  });

  test("shows everything that takes part, inside and outside Agents alike", async ({
    page,
  }) => {
    for (const name of [
      "Compare three papers, Evaluating",
      "You",
      "Reader 1, Model generating",
      "Critic, Agent active",
      /^Goal Judge/,
      /^paper paper-1\.pdf, Active/,
      /^comparison\.md, v2/,
      "Candidate #1, Defects found",
      "Candidate #3, Under review",
    ])
      await expect(node(page, name)).toBeVisible();
    const lanes = page.getByRole("group", { name: "Execution timeline" });
    for (const lane of [
      "Reader 1",
      "Critic",
      "Goal Judge",
      "paper paper-2.pdf",
    ])
      await expect(
        lanes.getByRole("button", { name: lane, exact: true }),
      ).toBeVisible();
    await expect(lanes).toContainText("4 / 8 max");
    await expect(lanes).toContainText("293.2K");
  });

  test("follows live, and takes in what happens", async ({ page, world }) => {
    const shelf = world.shelves[sharedId];
    await expect(control(page, "Live")).toHaveAttribute("aria-pressed", "true");
    await expect(node(page, /^appendix\.md/)).toHaveCount(0);
    shelf.artifacts.push(
      artifact({ id: uuid(510), name: "appendix.md", created_at: minutes(0) }),
    );
    shelf.messages.push(
      message({ id: uuid(170), body: "Published.", created_at: minutes(0) }),
    );
    await catchUp(page);
    await catchUp(page);
    await expect(node(page, /^appendix\.md/)).toBeVisible();
    await expect(control(page, "Live")).toHaveAttribute("aria-pressed", "true");
  });

  test("goes back in time, and returns to live with one click", async ({
    page,
  }) => {
    await seek(page).fill("60");
    await expect(control(page, "Return to live")).toBeVisible();
    await expect(node(page, /^Reader 1/)).toBeVisible();
    // The submissions came later, so they are not there yet.
    await expect(node(page, /^Candidate/)).toHaveCount(0);
    await page.getByRole("button", { name: "Preview upcoming nodes" }).click();
    await expect(node(page, "Candidate #1, Upcoming")).toBeVisible();
    await control(page, "Return to live").click();
    await expect(control(page, "Live")).toHaveAttribute("aria-pressed", "true");
    await expect(node(page, "Candidate #3, Under review")).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Preview upcoming nodes" }),
    ).toHaveCount(0);
  });

  test("jumps to landmarks, and steps with buttons and keys", async ({
    page,
  }) => {
    await playback(page).getByRole("button", { name: "Judgment #1" }).click();
    await expect(details(page)).toContainText("Judgment #1: 1 defect");
    await expect(control(page, "Return to live")).toBeVisible();
    // The line under the picture names the event that is shown.
    const current = page.locator('#main p[aria-live="polite"]');
    await expect(current).toContainText("Judgment #1: 1 defect");
    await page.keyboard.press("ArrowLeft");
    await expect(current).not.toContainText("Judgment #1: 1 defect");
    await page.keyboard.press("ArrowRight");
    await expect(current).toContainText("Judgment #1: 1 defect");
    await control(page, "Next event").click();
    await expect(current).not.toContainText("Judgment #1: 1 defect");
    await page.keyboard.press("Escape");
    await expect(
      details(page).getByRole("region", { name: "Deliverables & Artifacts" }),
    ).toBeVisible();
  });

  test("leaves the keys to whoever types", async ({ page }) => {
    await page.keyboard.press("ControlOrMeta+k");
    await page.getByRole("dialog").getByRole("searchbox").fill("a b");
    await page.keyboard.press("ArrowLeft");
    await page.keyboard.press("Escape");
    await expect(control(page, "Live")).toHaveAttribute("aria-pressed", "true");
  });

  test("hides a kind of thing on request", async ({ page }) => {
    const pill = page
      .getByRole("group", { name: "Visible graph layers" })
      .getByRole("button", { name: /^Work Claims/ });
    await pill.click();
    await expect(pill).toHaveAttribute("aria-pressed", "false");
    await expect(node(page, /^paper paper-1/)).toHaveCount(0);
    await pill.click();
    await expect(node(page, /^paper paper-1/)).toBeVisible();
  });

  test("tells about a node, and opens the exact Artifact version", async ({
    page,
  }) => {
    await node(page, /^Critic/).press("Enter");
    await expect(details(page)).toContainText("Claude Code");
    await expect(details(page)).toContainText("Read papers/paper-3.pdf");
    await page.getByRole("button", { name: "Back to Goal & summary" }).click();
    await node(page, "Candidate #1, Defects found").press("Enter");
    await expect(details(page)).toContainText(
      "Search comparison.md for paper 1: it is not there.",
    );
    await expect(details(page)).toContainText("Add paper 1 to the comparison.");
    await node(page, /^paper paper-2/).press("Enter");
    await expect(details(page)).toContainText("Next waiting");
    await node(page, /^comparison\.md/).press("Enter");
    await details(page)
      .getByRole("button", { name: "comparison.md v1" })
      .first()
      .click();
    await expect(page.getByRole("dialog")).toContainText("A first draft.");
  });

  test("can be zoomed and moved without losing anything", async ({ page }) => {
    const box = async () => (await node(page, "You").boundingBox())?.width ?? 0;
    await page.waitForTimeout(800);
    const before = await box();
    await page.getByRole("button", { name: "Zoom in" }).click();
    await expect.poll(box).toBeGreaterThan(before * 1.2);
    await page.getByRole("button", { name: "Fit to view" }).click();
    await expect.poll(box).toBeLessThan(before * 1.1);
  });
});

test.describe("the graph of a Task that ended", () => {
  test.beforeEach(async ({ page, world }) => {
    endTask(busyTask(world));
    await page.goto(address);
    await expect(node(page, "Compare three papers, Completed")).toBeVisible();
  });

  test("replays from the start at the chosen speed", async ({ page }) => {
    await expect(playback(page)).toContainText("Task finished");
    await expect(
      playback(page).getByRole("button", { name: /live/i }),
    ).toHaveCount(0);
    await expect(
      page.getByRole("group", { name: "Playback speed" }).getByRole("button"),
    ).toHaveText(["1x", "5x", "15x", "60x"]);
    const end = await position(page);
    await page.keyboard.press("Space");
    await expect(control(page, "Pause")).toBeVisible();
    await expect(node(page, /^Candidate/)).toHaveCount(0);
    await expect.poll(() => position(page)).toBeLessThan(end);
    const early = await position(page);
    await page.clock.runFor(3_000);
    await expect.poll(() => position(page)).toBeGreaterThan(early);
    await page.keyboard.press("Space");
    await expect(control(page, "Play")).toBeVisible();
    const paused = await position(page);
    await page.clock.runFor(3_000);
    expect(await position(page)).toBe(paused);
    await control(page, "1x").click();
    await expect(control(page, "1x")).toHaveAttribute("aria-pressed", "true");
  });

  test("runs faster at 60x than at 1x", async ({ page }) => {
    const covered = async (speed: string) => {
      await playback(page)
        .getByRole("button", { name: "Goal", exact: true })
        .click();
      await control(page, speed).click();
      const from = await position(page);
      await control(page, "Play").click();
      await page.clock.runFor(4_000);
      await control(page, "Pause").click();
      return (await position(page)) - from;
    };
    const slow = await covered("1x");
    expect(await covered("60x")).toBeGreaterThan(slow + 5);
  });
});

test("hundreds of Runs stand together by Agent", async ({ page, world }) => {
  crowdedTask(world);
  await page.goto(address);
  await expect(node(page, /^Scout/)).toHaveCount(1);
  await expect(node(page, /^Scout/)).toHaveAccessibleName(/\/\d+ active/);
  expect(await graph(page).getByRole("button").count()).toBeLessThan(40);
  await node(page, /^Scout/).press("Enter");
  await expect(details(page)).toContainText("Grouped items");
});

test.describe("on a phone", () => {
  test.use({ viewport: { width: 390, height: 844 } });
  test("there is the list and no graph", async ({ page, world }) => {
    busyTask(world);
    await page.goto(address);
    await expect(
      page.getByRole("heading", { name: "Critic", exact: true }),
    ).toBeVisible();
    await expect(graph(page)).toHaveCount(0);
    await expect(page.getByRole("group", { name: "Show as" })).toHaveCount(0);
  });
});

test("the list says what each Run does, and what it lost", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(address);
  await showRuns(page);
  const card = (name: string) =>
    page
      .getByRole("article")
      .filter({ has: page.getByRole("heading", { name, exact: true }) });
  await page.getByRole("button", { name: "Critic", exact: true }).click();
  await expect(card("Critic")).toContainText(
    "All published Artifacts are intact.",
  );
  // What only an operator needs stays folded.
  await expect(
    card("Critic").getByText("Restored with checkpoint gap"),
  ).toBeHidden();
  await card("Critic").getByText("Diagnostics").click();
  await expect(
    card("Critic").getByText("Restored with checkpoint gap"),
  ).toBeVisible();
  await expect(card("Reader 1")).toBeVisible();
  await expect(card("Goal Judge")).toBeVisible();
});

test("a stalled Run carries a warning, and ended ones are listed apart", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].tasks.push(
    detail({
      runs: [
        run({ stall_warned_at: minutes(-5) }),
        run({ id: secondRun, phase: "retired" }),
        run({ id: judgeRun, role_kind: "goal_judge", phase: "completed" }),
      ],
    }),
  );
  await page.goto(address);
  await showRuns(page);
  // The warning shows before anyone opens the row.
  await expect(page.getByText("Stalled", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Reader 1", exact: true }).click();
  await expect(page.getByText(/No recent progress \(flagged/)).toBeVisible();
  await expect(
    page.getByRole("heading", { name: "Completed & retired Runs" }),
  ).toBeVisible();
});

test("what waits for a person is one click away", async ({ page, world }) => {
  busyTask(world).approvals.push(consent());
  await page.goto(address);
  await page
    .locator("#main")
    .getByRole("button", { name: /^1 item/ })
    .click();
  await expect(
    page.getByRole("region", { name: "Approve or reject call" }),
  ).toBeVisible();
});

test("a graph that cannot be read says so, and comes back", async ({
  page,
  world,
}) => {
  busyTask(world);
  world.failing.add("GET /api/workspaces/:ws/tasks/:task/timeline");
  await page.goto(address);
  await catchUp(page);
  await expect(page.locator("#main").getByRole("alert")).toBeVisible();
  world.failing.clear();
  await page.locator("#main").getByRole("button", { name: "Retry" }).click();
  await expect(node(page, /^Reader 1/)).toBeVisible();
});
