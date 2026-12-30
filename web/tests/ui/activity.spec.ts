/** What the Runs of a Task do: a graph, live or replayed, and a list. */
import type { Page } from "@playwright/test";
import { addRuns, busyTask, endTask } from "../busy-task.ts";
import { glyphs } from "../../src/tasks/graph/marks.ts";
import { SIMPLE_ICON_PATHS } from "../../src/vendor-logos.ts";
import { crowdedTask } from "../crowded-task.ts";
import {
  activity,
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
  thirdRun,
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
/** One column of the board, by its title. */
const column = (page: Page, title: string) =>
  page
    .getByRole("region", { name: "Run Kanban board" })
    .getByRole("region", { name: new RegExp(`^${title}`) });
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
      "Reader 1, Model reasoning",
      "Critic, Running Read papers/paper-1.pdf",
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

  test("tells what a Run thinks and does while it goes on", async ({
    page,
    world,
  }) => {
    await node(page, /^Critic/).press("Enter");
    const pane = details(page);
    await expect(pane).toContainText("Running Read papers/paper-1.pdf");
    await expect(
      pane.getByRole("region", { name: /^Execution history/ }),
    ).toBeVisible();
    await expect(pane).toContainText("Agent turn");
    await expect(pane).toContainText("Tool used");
    // What it wrote stands between what it did.
    await expect(pane).toContainText("Paper 3 has no control group.");
    const search = pane
      .getByRole("listitem")
      .filter({ hasText: "Grep “control group”" });
    await expect(search).toContainText("papers");
    // One line first; what it got and gave back is not even there until asked.
    await expect(search).not.toContainText("Arguments & target");
    await expect(search.locator("pre")).toHaveCount(0);
    await search.getByText("Grep “control group”").click();
    await expect(search).toContainText("Arguments & target");
    await expect(search).toContainText('"query": "control group"');
    await expect(search).toContainText('"matches": 3');
    await search.getByText("Grep “control group”").click();
    await expect(search.locator("pre")).toHaveCount(0);

    const running = pane.locator('[aria-current="step"]');
    await expect(running.last()).toContainText("Read papers/paper-1.pdf");
    const log = world.shelves[sharedId].activities;
    const last = log.filter(({ run_id }) => run_id === thirdRun).at(-1);
    log.push(
      activity({
        id: uuid(2399),
        run_id: thirdRun,
        harness_kind: "claude_code",
        sequence: last!.sequence + 1,
        label: "Bash python check.py",
        status: "in_progress",
        started_at: minutes(0),
        finished_at: null,
      }),
    );
    await catchUp(page);
    await catchUp(page);
    await expect(running.last()).toContainText("Bash python check.py");
  });

  test("folds its lines and the column with their names", async ({ page }) => {
    const lanes = page.getByRole("group", { name: "Execution timeline" });
    for (const [group, line] of [
      [/^Agents \(/, "Critic"],
      [/^Work Claims \(/, "paper paper-2.pdf"],
    ] as const) {
      const head = lanes.getByRole("button", { name: group });
      const lane = lanes.getByRole("button", { name: line, exact: true });
      await expect(head).toHaveAttribute("aria-expanded", "true");
      await head.click();
      await expect(lane).toHaveCount(0);
      await head.click();
      await expect(lane).toBeVisible();
    }
    const critic = lanes.getByRole("button", { name: "Critic", exact: true });
    const width = async () => (await critic.boundingBox())?.width ?? 0;
    expect(await width()).toBeGreaterThan(80);
    await page.getByRole("button", { name: "Collapse lane list" }).click();
    await expect.poll(width).toBeLessThan(40);
    await page.getByRole("button", { name: "Show lane list" }).click();
    await expect.poll(width).toBeGreaterThan(80);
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

test("a dozen Runs and more each have a square of their own", async ({
  page,
  world,
}) => {
  addRuns(busyTask(world), 16);
  await page.goto(address);
  await expect(node(page, /^Reader \d+/)).toHaveCount(15);
  await expect(node(page, /^Critic/)).toHaveCount(1);
  // Many circles close to each other are hard to look at.
  await expect(graph(page).locator("circle")).toHaveCount(0);

  const lanes = page.getByRole("group", { name: "Execution timeline" });
  const runs = lanes.getByRole("button", { name: /^Reader \d+$/ });
  await expect(runs).toHaveCount(0);
  const agents = lanes.getByRole("button", { name: /^Agents \(/ });
  await expect(agents).toHaveAttribute("aria-expanded", "false");
  await agents.click();
  await expect(agents).toHaveAttribute("aria-expanded", "true");
  await expect(runs).toHaveCount(15);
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
  test("there is the board and no graph", async ({ page, world }) => {
    busyTask(world);
    await page.goto(address);
    await expect(
      page.getByRole("heading", { name: "Critic", exact: true }),
    ).toBeVisible();
    await expect(graph(page)).toHaveCount(0);
    await expect(page.getByRole("group", { name: "Show as" })).toHaveCount(0);
    // Without a pane beside the board, the thread opens above it.
    await page
      .getByRole("article")
      .filter({ hasText: "Critic" })
      .getByRole("button", { name: "Open execution history" })
      .click();
    const thread = page.getByRole("dialog");
    await expect(thread).toContainText("Running Read papers/paper-1.pdf");
    await page.keyboard.press("Escape");
    await expect(thread).toHaveCount(0);
    // The columns stand below each other, as wide as the screen.
    const boxes = await Promise.all(
      ["Queued", "Active", "Waiting", "Finished"].map((title) =>
        column(page, title).boundingBox(),
      ),
    );
    for (const [index, box] of boxes.entries()) {
      expect(box!.width).toBeGreaterThan(300);
      if (index > 0) expect(box!.y).toBeGreaterThan(boxes[index - 1]!.y);
    }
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
  await expect(card("Critic")).not.toContainText("All published Artifacts");
  await card("Critic").getByText("Run details").click();
  // To look at the diagnostics does not open the history as well.
  await expect(
    details(page).getByRole("region", { name: /^Execution history/ }),
  ).toHaveCount(0);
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

test("a card opens the execution history of its Run beside the board", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(address);
  await showRuns(page);
  const history = details(page).getByRole("region", {
    name: /^Execution history/,
  });
  const reader = page.getByRole("article").filter({ hasText: "Reader 1" });
  const open = reader.getByRole("button", { name: "Open execution history" });
  await open.click();
  await expect(history).toContainText("Model reasoning");
  await expect(history).toContainText("file_read papers/paper-1.pdf");
  await expect(open).toHaveAttribute("aria-pressed", "true");
  await open.click();
  await expect(history).toHaveCount(0);
  // Anywhere on the card does, not just its buttons.
  await page
    .getByRole("article")
    .filter({ hasText: "Critic" })
    .click({ position: { x: 4, y: 4 } });
  await expect(history).toContainText("Read papers/paper-3.pdf");
  // The same Run stays open in the graph.
  await page
    .getByRole("group", { name: "Show as" })
    .getByRole("button", { name: "Graph" })
    .click();
  await expect(node(page, /^Critic/)).toBeVisible();
  await expect(details(page)).toContainText("Read papers/paper-3.pdf");
});

test("each engine carries its own mark", async ({ page, world }) => {
  const shelf = busyTask(world);
  shelf.tasks[0].runs[1].engine_kind = "codex";
  await page.goto(address);
  const paths = (name: RegExp) =>
    node(page, name)
      .locator("path")
      .evaluateAll((all) => all.map((path) => path.getAttribute("d")));
  await expect(node(page, /^Critic/)).toBeVisible();
  expect(await paths(/^Critic/)).toContain(SIMPLE_ICON_PATHS.anthropic);
  expect(await paths(/^Reader 2/)).toContain(SIMPLE_ICON_PATHS.openai);
  expect(await paths(/^Reader 1/)).toContain(glyphs.robot);
  // No letter stands in for a mark.
  for (const name of [/^Reader 1/, /^Reader 2/, /^Critic/])
    await expect(
      node(page, name).locator("text", { hasText: /^[A-Z]$/ }),
    ).toHaveCount(0);
});

test("every Run stands in the column of where it is in its life", async ({
  page,
  world,
}) => {
  const waiting = { wait_reason: "human_question" } as const;
  world.shelves[sharedId].tasks.push(
    detail({
      runs: [
        run({ stall_warned_at: minutes(-5) }),
        run({ id: secondRun, phase: "retired" }),
        run({ id: thirdRun, phase: "waiting_for_human", ...waiting }),
        run({ id: judgeRun, role_kind: "goal_judge", phase: "completed" }),
      ],
    }),
  );
  await page.goto(address);
  await showRuns(page);
  for (const [title, count] of [
    ["Queued", 0],
    ["Active", 1],
    ["Waiting", 1],
    ["Finished", 2],
  ] as const) {
    await expect(
      column(page, title).getByRole("heading", { level: 3 }),
    ).toHaveText(new RegExp(`^${title}\\s*${count}$`));
    await expect(column(page, title).getByRole("article")).toHaveCount(count);
    await expect(column(page, title).getByText("No Runs")).toHaveCount(
      count === 0 ? 1 : 0,
    );
    // Beside an open pane the board scrolls instead of squashing its cards.
    const box = await column(page, title).boundingBox();
    expect(box!.width).toBeGreaterThanOrEqual(240);
  }
  // The warning shows before anyone opens the details.
  const active = column(page, "Active");
  await expect(active.getByText("Stalled", { exact: true })).toBeVisible();
  await active.getByText("Run details").click();
  await expect(active.getByText(/No recent progress \(flagged/)).toBeVisible();
});

test("a column with hundreds of Runs shows them page by page", async ({
  page,
  world,
}) => {
  addRuns(busyTask(world), 120);
  await page.goto(address);
  await showRuns(page);
  const active = column(page, "Active");
  await expect(active.getByRole("heading", { level: 3 })).toContainText("121");
  await expect(active.getByRole("article")).toHaveCount(50);
  await active.getByRole("button", { name: "Load 50 more" }).click();
  await expect(active.getByRole("article")).toHaveCount(100);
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

test("tables, JSON and code open here, and nothing in them runs", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  const files = [
    ["sizes.tsv", "text/tab-separated-values", "paper\tsize, all\none\t40\n"],
    ["result.json", "application/json", '{"best":2,"why":["evidence"]}'],
    ["check.py", "text/x-python", 'print("<img src=x onerror=alert(1)>")\n'],
    ["notes.txt", "text/plain", "one\ntwo\nthree\n"],
    ["long.log", "text/plain", `${"line\n".repeat(19_999)}the last one\n`],
  ] as const;
  for (const [index, [name, media_type, content]] of files.entries()) {
    const id = uuid(520 + index);
    shelf.artifacts.push(
      artifact({ id, name, media_type, created_at: minutes(-2) }),
    );
    world.contents[`${id}@1`] = content;
  }
  await page.goto(address);
  const dialog = page.getByRole("dialog");
  const open = async (name: string) => {
    await details(page)
      .getByRole("button", { name: new RegExp(`^${name}`) })
      .first()
      .click();
    await expect(dialog).toBeVisible();
  };
  const close = async () => {
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
  };

  await open("sizes.tsv");
  // Only a tab separates cells, so the comma stays where it is.
  await expect(dialog.getByText("size, all", { exact: true })).toBeVisible();
  await close();

  await open("result.json");
  await expect(dialog).toContainText('  "best": 2,');
  await dialog.getByRole("button", { name: "Raw", exact: true }).click();
  await expect(dialog).toContainText('{"best":2,"why":["evidence"]}');
  await close();

  await open("check.py");
  await expect(dialog).toContainText('print("<img src=x onerror=alert(1)>")');
  await expect(dialog.locator("img")).toHaveCount(0);
  await close();

  await open("notes.txt");
  await expect(dialog).toContainText("3 lines");
  await expect(dialog.getByRole("button", { name: "Copy text" })).toBeVisible();
  await close();

  await open("long.log");
  await expect(dialog).toContainText("20000 lines");
  // The rest of a long file comes as someone gets there.
  await expect(dialog).not.toContainText("the last one");
  const box = dialog.locator("div:has(> div > pre)");
  await expect
    .poll(async () => {
      await box.evaluate((element) => element.scrollTo(0, 1e9));
      return dialog.getByText("the last one").count();
    })
    .toBe(1);
});
