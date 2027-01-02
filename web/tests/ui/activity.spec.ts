/** What the Runs of a Task do: a graph, live or replayed, and a list. */
import type { Page } from "@playwright/test";
import { addRuns, busyTask, endTask } from "../busy-task.ts";
import { glyphs } from "../../src/tasks/graph/marks.ts";
import { SIMPLE_ICON_PATHS } from "../../src/vendor-logos.ts";
import { crowdedTask } from "../crowded-task.ts";
import {
  activity,
  artifact,
  claim,
  consent,
  detail,
  firstRun,
  judgeRun,
  member,
  message,
  minutes,
  run,
  secondRun,
  sharedId,
  taskId,
  thirdRun,
  uuid,
} from "../workspace-data.ts";
import { steps, watchedTask } from "../watched-task.ts";
import { catchUp, expect, sentTo, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";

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

test("Peer Wait and interrupted Notice lead back to the original Message beyond the first page", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  const [task] = shelf.tasks;
  const recipient = task.runs[1];
  recipient.phase = "waiting_for_operation";
  recipient.wait_reason = "peer";
  recipient.wait_detail = "peer_wait";
  recipient.peer_wait = {
    registered_at: minutes(-2),
    registered_at_task_seq: 25,
    deadline_at: minutes(3),
    impossible: [],
    any_of: [{ kind: "message_from", run_id: firstRun }],
  };
  const original = message({
    id: uuid(9800),
    body: "Recheck paper 2",
    recipient_run_ids: [secondRun],
    priority: "urgent",
    reason: "Duplicate work",
    created_at: minutes(-5),
  });
  shelf.messages.push(
    original,
    ...Array.from({ length: 201 }, (_, i) =>
      message({ id: uuid(9900 + i), created_at: minutes(-1) }),
    ),
  );
  task.notices = [
    {
      id: uuid(9810),
      run_id: secondRun,
      message_id: original.id,
      kind: "mention",
      priority: "urgent",
      created_at: minutes(-5),
      delivery_state: "presented",
      interrupted_at: minutes(-4.9),
      presented_at: minutes(-4.8),
    },
  ];
  await page.goto(`${address}&run=${secondRun}`);
  await expect(details(page)).toContainText("Message from Reader 1");
  await expect(details(page)).toContainText("Inference interrupted");
  await expect(details(page)).toContainText("Reader 1 messaged Reader 2");
  await expect(
    details(page).getByRole("link", { name: "Open original message" }).first(),
  ).toHaveAttribute("href", new RegExp(original.id));
  await showRuns(page);
  const notice = page
    .getByRole("region", { name: "Run Kanban board" })
    .getByRole("region", { name: "Notices" });
  await expect(notice).toContainText("Presented");
  await notice.getByRole("link", { name: "Open original message" }).click();
  const target = page
    .getByRole("article")
    .filter({ hasText: "Recheck paper 2" });
  await expect(target).toBeInViewport();
  await expect(target).toBeFocused();
  await expect(target).toContainText("Duplicate work");
  await expect(target).toContainText("@Reader 2");
});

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
      "Reader 1, Awaiting model reply",
      "Critic, Reading papers/paper-1.pdf",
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
    await expect(pane).toContainText("Reading papers/paper-1.pdf");
    await expect(
      pane.getByRole("region", { name: /^Execution history/ }),
    ).toBeVisible();
    await expect(pane).toContainText("Agent turn");
    await expect(pane).toContainText("Tool used");
    // What it wrote stands between what it did.
    await expect(pane).toContainText("Paper 3 has no control group.");
    const search = pane
      .getByRole("listitem")
      .filter({ hasText: "Searched papers for “control group”" });
    // One line first; what it got and gave back is not even there until asked.
    await expect(search).not.toContainText("Arguments & target");
    await expect(search.locator("pre")).toHaveCount(0);
    await search.getByText("Searched papers for “control group”").click();
    await expect(search).toContainText("Arguments & target");
    await expect(search).toContainText('"query": "control group"');
    await expect(search).toContainText('"matches": 3');
    await search.getByText("Searched papers for “control group”").click();
    await expect(search.locator("pre")).toHaveCount(0);

    const running = pane.locator('[aria-current="step"]');
    await expect(running.last()).toContainText("Reading papers/paper-1.pdf");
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
    await expect(running.last()).toContainText("Running python check.py");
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

test.describe("the count of Work Claims", () => {
  const words = {
    en: {
      locale: "en-US",
      layers: "Visible graph layers",
      tracks: "Execution timeline",
      slider: "Timeline position",
      pill: (held: number) => `Work Claims ${held}`,
      group: (held: number) => `Work Claims (${held})`,
      held: (held: number) => `${held} held`,
    },
    ja: {
      locale: "ja-JP",
      layers: "表示レイヤー",
      tracks: "実行タイムライン",
      slider: "タイムライン位置",
      pill: (held: number) => `作業ロック ${held}`,
      group: (held: number) => `作業ロック（${held}）`,
      held: (held: number) => `${held} 件ロック中`,
    },
  };
  for (const [language, copy] of Object.entries(words))
    test(`is of those held at the moment shown (${language})`, async ({
      page,
      world,
    }) => {
      const shelf = busyTask(world);
      // Two are held for one more minute; three are over already.
      for (const held of shelf.claims) held.expires_at = minutes(1);
      for (const [index, released_at] of [
        minutes(-18),
        minutes(-17),
        null,
      ].entries())
        shelf.claims.push(
          claim({
            id: uuid(700 + index),
            resource_key: `page-${index}`,
            initial_granted_at: minutes(-20),
            expires_at: minutes(-15),
            released_at,
          }),
        );
      await page.addInitScript(
        (locale) => localStorage.setItem("aidash-locale", locale),
        copy.locale,
      );
      await page.goto(address);
      const lanes = page.getByRole("group", { name: copy.tracks });
      const shows = async (held: number) => {
        await expect(
          page
            .getByRole("group", { name: copy.layers })
            .getByRole("button", { name: copy.pill(held), exact: true }),
        ).toBeVisible();
        await expect(
          lanes.getByRole("button", { name: copy.group(held), exact: true }),
        ).toBeVisible();
        await expect(
          lanes.getByText(copy.held(held), { exact: true }),
        ).toBeVisible();
      };
      await shows(2);
      // What the pointer rests on says the same as the end of its line.
      const line = lanes.locator('[data-row="claims"]');
      const { width, height } = (await line.boundingBox())!;
      await line.hover({ position: { x: width - 4, y: height / 2 } });
      await expect(page.getByText(copy.held(2), { exact: true })).toHaveCount(
        2,
      );
      // Claims that come later do not count at an earlier moment.
      await page.getByRole("slider", { name: copy.slider }).fill("60");
      await shows(0);
      await page.keyboard.press("Escape");
      await page.reload();
      await shows(2);
      await page.clock.runFor(61_000);
      await shows(0);
    });

  test("is the same for a cluster of them", async ({ page, world }) => {
    // All of one kind, so that one cluster holds what the group counts.
    const shelf = crowdedTask(world);
    shelf.claims = shelf.claims.filter((each) => each.resource_kind === "part");
    for (const each of shelf.claims)
      if (Date.parse(each.expires_at) > Date.parse(minutes(0)))
        each.expires_at = minutes(10);
    await page.goto(address);
    const lanes = page.getByRole("group", { name: "Execution timeline" });
    const head = lanes.getByRole("button", { name: /^Work Claims \(\d+\)$/ });
    const held = Number((await head.innerText()).match(/\d+/)?.[0]);
    expect(held).toBeGreaterThan(0);
    expect(held).toBeLessThan(world.shelves[sharedId].claims.length);
    const cluster = node(page, `part, ${held} held`);
    await cluster.press("Enter");
    await expect(details(page)).toContainText(`${held} held`);
    // The list has those that are over as well, so its title counts nothing.
    await expect(
      details(page).getByRole("heading", { name: "Grouped items" }),
    ).toHaveText("Grouped items");
  });
});

for (const [language, copy] of Object.entries({
  en: {
    locale: "en-US",
    label: "Hide inactive lines",
    keep: "Keep all",
    minute: "After 1m",
    now: "Immediately",
  },
  ja: {
    locale: "ja-JP",
    label: "無効になった線が消去されるまでの時間",
    keep: "すべて残す",
    minute: "1分後",
    now: "直ちに消す",
  },
}))
  test(`lines go once what they stand for is over (${language})`, async ({
    page,
    world,
  }) => {
    const shelf = busyTask(world);
    // One is held for long, one for another minute, and one is over.
    shelf.claims[0].expires_at = minutes(20);
    shelf.claims[1].expires_at = minutes(1);
    shelf.claims[1].hard_cap_at = minutes(20);
    shelf.claims.push(
      claim({
        id: uuid(700),
        resource_key: "page-0",
        initial_granted_at: minutes(-20),
        expires_at: minutes(-15),
        released_at: minutes(-18),
      }),
    );
    await page.addInitScript(
      (locale) => localStorage.setItem("aidash-locale", locale),
      copy.locale,
    );
    await page.goto(address);
    const lines = (layer: string) =>
      page.locator(`.task-graph g.wire.layer-${layer}:not([display])`);
    const choice = page.getByRole("combobox", { name: copy.label });
    await expect(choice.locator("option:checked")).toHaveText(copy.minute);
    await expect(lines("claims")).toHaveCount(2);
    const joined = await lines("runs").count();
    expect(joined).toBeGreaterThan(0);

    await choice.selectOption({ label: copy.keep });
    await expect(lines("claims")).toHaveCount(3);
    expect(await lines("board").count()).toBeGreaterThan(0);
    await choice.selectOption({ label: copy.now });
    await expect(lines("claims")).toHaveCount(2);
    await expect(lines("board")).toHaveCount(0);
    await expect(lines("runs")).toHaveCount(joined);

    // Nothing happens but that time goes by: the lease ends, then its line.
    await choice.selectOption({ label: copy.minute });
    await page.clock.runFor(70_000);
    await expect(lines("claims")).toHaveCount(2);
    await choice.selectOption({ label: copy.now });
    await expect(lines("claims")).toHaveCount(1);
    await choice.selectOption({ label: copy.minute });
    await expect(lines("claims")).toHaveCount(2);
    await page.clock.runFor(55_000);
    await expect(lines("claims")).toHaveCount(1);
    await expect(lines("runs")).toHaveCount(joined);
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

  test("marks the Task as completed only from its end on", async ({ page }) => {
    const hub = graph(page).locator(".figure.task");
    await expect(hub).toHaveClass(/\bcompleted\b/);
    await expect(hub.locator(".badge")).toHaveClass(/\bis-check\b/);
    await playback(page)
      .getByRole("button", { name: "Goal", exact: true })
      .click();
    await expect(hub).toHaveClass(/\b(working|quiet)\b/);
    await expect(hub).not.toHaveClass(/\bcompleted\b/);
    await expect(hub.locator(".badge")).toBeHidden();
    // The Task as it is now stays in sight while its past is replayed.
    await expect(
      page.getByRole("region", { name: "Task completion summary" }),
    ).toBeVisible();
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

for (const [language, copy] of Object.entries({
  en: {
    locale: "en-US",
    graph: "Task activity graph",
    lanes: "Execution timeline",
    agents: /^Agents \(/,
    showAs: "Show as",
    runs: "Runs",
    between: "Participating (next turn)",
    retired: "Retired (exited Task)",
  },
  ja: {
    locale: "ja-JP",
    graph: "タスクアクティビティグラフ",
    lanes: "実行タイムライン",
    agents: /^エージェント一覧/,
    showAs: null,
    runs: null,
    between: "参加中・次ターン待機",
    retired: "離脱済み（参加終了）",
  },
}))
  test(`a Run between turns is told apart from one that left (${language})`, async ({
    page,
    world,
  }) => {
    world.shelves[sharedId].tasks.push(
      detail({ runs: [run(), run({ id: secondRun, phase: "retired" })] }),
    );
    await page.addInitScript(
      (locale) => localStorage.setItem("aidash-locale", locale),
      copy.locale,
    );
    await page.goto(address);
    const picture = page.getByRole("group", { name: copy.graph });
    const here = picture.getByRole("button", {
      name: `Reader 1, ${copy.between}`,
      exact: true,
    });
    const gone = picture.getByRole("button", {
      name: `Reader 2, ${copy.retired}`,
      exact: true,
    });
    await expect(here).toHaveCSS("opacity", "1");
    await expect(here.locator(".badge")).toBeHidden();
    await expect(gone).toHaveCSS("opacity", "0.5");
    await expect(gone.locator(".badge.is-exit")).toBeVisible();
    await expect(gone.locator(".shape")).toHaveCSS(
      "stroke-dasharray",
      "3px, 3px",
    );

    const lanes = page.getByRole("group", { name: copy.lanes });
    const lane = (name: string) =>
      lanes.getByRole("button", { name, exact: true });
    const agents = lanes.getByRole("button", { name: copy.agents });
    if ((await agents.getAttribute("aria-expanded")) === "false")
      await agents.click();
    await expect(lane("Reader 1")).toHaveCSS("opacity", "1");
    await expect(lane("Reader 1").locator(".bg-brand-mark")).toBeVisible();
    await expect(lane("Reader 2")).toHaveCSS("opacity", "0.55");
    await expect(lane("Reader 2").locator(".bg-brand-mark")).toHaveCount(0);

    // The sign stays when the picture steps back behind something else.
    await here.press("Enter");
    await expect(details(page)).toContainText(copy.between);
    await expect(gone.locator(".badge.is-exit")).toBeVisible();
    await gone.press("Enter");
    await expect(details(page)).toContainText(copy.retired);

    if (!copy.showAs) return;
    await showRuns(page);
    const card = (name: string) =>
      page.getByRole("article").filter({ hasText: name });
    await expect(card("Reader 2")).toContainText(copy.retired);
    await expect(card("Reader 2")).toHaveCSS("border-style", "dashed");
    await expect(card("Reader 1")).toHaveCSS("border-style", "solid");
  });

for (const [language, copy] of Object.entries({
  en: {
    locale: "en-US",
    graph: "Task activity graph",
    slider: "Timeline position",
    data: "Data files (4), part-3.json, part-2.json +2 more",
    doc: "Documents (2), note-1.md, note-0.md",
    title: "Data files (4)",
    earlier: "Data files (3), part-2.json, part-1.json +1 more",
  },
  ja: {
    locale: "ja-JP",
    graph: "タスクアクティビティグラフ",
    slider: "タイムライン位置",
    data: "データ（4 件）, part-3.json, part-2.json ほか2件",
    doc: "ドキュメント（2 件）, note-1.md, note-0.md",
    title: "データ（4 件）",
    earlier: "データ（3 件）, part-2.json, part-1.json ほか1件",
  },
}))
  test(`Artifacts stand on a stack for each kind (${language})`, async ({
    page,
    world,
  }) => {
    const shelf = busyTask(world);
    const names = [
      ...[0, 1].map((index) => `notes/note-${index}.md`),
      ...[0, 1, 2, 3].map((index) => `out/part-${index}.json`),
      ...[0, 1, 2, 3, 4, 5].map((index) => `page-${index}.md`),
    ];
    shelf.artifacts.push(
      ...names.map((name, index) =>
        artifact({
          id: uuid(800 + index),
          name,
          size_bytes: 1000 * (index + 1),
          created_at: minutes(-40 + 2 * index),
        }),
      ),
    );
    await page.addInitScript(
      (locale) => localStorage.setItem("aidash-locale", locale),
      copy.locale,
    );
    await page.goto(address);
    const picture = page.getByRole("group", { name: copy.graph });
    const stack = (name: string) =>
      picture.getByRole("button", { name, exact: true });
    await expect(stack(copy.data)).toBeVisible();
    await expect(stack(copy.doc)).toBeVisible();
    await expect(stack(copy.data).locator(".number")).toHaveText("×4");
    await expect(stack(copy.data).locator(".name")).toHaveText(copy.title);
    await expect(stack(copy.data).locator("circle")).toHaveCount(0);

    await stack(copy.data).press("Enter");
    const pane = details(page);
    await expect(
      pane.getByRole("heading", { name: copy.title, exact: true }),
    ).toBeVisible();
    const rows = pane.getByRole("button", { name: /^out\/part-\d\.json/ });
    await expect(rows).toHaveText([
      /^out\/part-3\.json\s*v1, 6\s*kB$/i,
      /^out\/part-2\.json\s*v1, 5\s*kB$/i,
      /^out\/part-1\.json\s*v1, 4\s*kB$/i,
      /^out\/part-0\.json\s*v1, 3\s*kB$/i,
    ]);

    // At an earlier moment the stack holds only what was there.
    const slider = page.getByRole("slider", { name: copy.slider });
    const [least, most] = await Promise.all(
      ["min", "max"].map(async (end) => Number(await slider.getAttribute(end))),
    );
    for (let at = most; at > least; at -= (most - least) / 100) {
      await slider.fill(String(Math.round(at)));
      if ((await stack(copy.earlier).count()) > 0) break;
    }
    await expect(stack(copy.earlier).locator(".number")).toHaveText("×3");

    await rows.first().click();
    await expect(
      pane.getByRole("heading", { name: "out/part-2.json", exact: true }),
    ).toBeVisible();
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
    await expect(thread).toContainText("Reading papers/paper-1.pdf");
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
  await expect(history).toContainText("Read papers/paper-1.pdf ×2");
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

test.describe("one Run, by its own address", () => {
  const historyOf = (run: string) => `${address}&run=${run}`;
  const history = (page: Page) =>
    details(page).getByRole("region", {
      name: /^(Execution history|実行履歴)/,
    });
  /** The line of one step. */
  const step = (page: Page, text: string) =>
    history(page).getByRole("listitem").filter({ hasText: text });
  const actions = (page: Page, name: string) =>
    page.getByRole("group", { name: `Actions for ${name}` });
  const inJapanese = (page: Page) =>
    page.addInitScript(() => localStorage.setItem("aidash-locale", "ja-JP"));
  const readTexts = "GET /api/workspaces/:ws/tasks/:task/activities/:activity";

  test("opens beside the graph, and the address follows another choice", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    await page.goto(historyOf(thirdRun));
    await expect(history(page)).toBeVisible();
    await expect(details(page)).toContainText("Critic");
    await node(page, /^Reader 1/).press("Enter");
    await expect(page).toHaveURL(historyOf(firstRun));
    await page.getByRole("button", { name: "Back to Goal & summary" }).click();
    await expect(page).toHaveURL(address);
    // The way back leads to what was open before.
    await page.goto(historyOf(uuid(999)));
    await expect(node(page, /^Reader 1/)).toBeVisible();
    await expect(history(page)).toHaveCount(0);
  });

  test("says in one sentence what each step did and how it went", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    await page.goto(historyOf(thirdRun));
    for (const [line, look] of [
      ["Ran the unit tests: failed (exit code 1)", /text-destructive/],
      ["Edited src/runtime.rs (+2/−1)", /text-foreground/],
      ["Ran command (not recorded)", /text-foreground/],
      ["Read papers/paper-9.pdf", /text-muted-foreground/],
      ["Looked up 3 Memory notes", /text-muted-foreground/],
    ] as const)
      await expect(history(page).getByText(line, { exact: true })).toHaveClass(
        look,
      );
    // Whatever was looked for in the Memory is nobody's business.
    await expect(history(page)).not.toContainText("control groups");
    await expect(
      step(page, "Looked up 3 Memory notes").locator("details"),
    ).toHaveCount(0);
  });

  test("says the same in Japanese, with what it waits for", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    await inJapanese(page);
    await page.goto(historyOf(thirdRun));
    for (const line of [
      "「Run the unit tests」を実行した：失敗（終了コード 1）",
      "src/runtime.rs を編集した（+2/−1）",
      "コマンドを実行した（記録なし）",
      "3件のメモリを参照した",
      "papers/paper-1.pdf を読み込み中",
    ])
      await expect(history(page)).toContainText(line);
    await page.goto(historyOf(firstRun));
    await expect(details(page)).toContainText(/モデルの返答待ち 1分\d+秒/);
    await expect(history(page)).toContainText(
      "papers/paper-1.pdf を読んだ（2回）",
    );
    await page.goto(historyOf(secondRun));
    await expect(details(page)).toContainText("再試行の待機中");
  });

  test("tells what holds it up, and for how long already", async ({
    page,
    world,
  }) => {
    const [reader] = watchedTask(world).tasks[0].runs;
    await page.goto(historyOf(firstRun));
    const badge = details(page).getByText(/^Awaiting model reply · /);
    await expect(badge).toBeVisible();
    const before = await badge.textContent();
    await page.clock.runFor(3_000);
    await expect(badge).not.toHaveText(before!);
    Object.assign(reader, { phase: "ready", wait_detail: "worker_slot" });
    world.shelves[sharedId].activities = [];
    await page.reload();
    await expect(details(page)).toContainText("Awaiting a free Worker · ");
  });

  test("a step shows its command, its diff and its output only when asked", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    await page.goto(historyOf(thirdRun));
    const tests = step(page, "Ran the unit tests");
    await expect(tests).toBeVisible();
    await expect(tests.locator("pre")).toHaveCount(0);
    expect(world.reads.get(readTexts)).toBeUndefined();
    await tests.getByText("Ran the unit tests").click();
    await expect(tests).toContainText("-p runtime");
    await expect(tests).toContainText("test keeps_order ... FAILED");
    await expect(tests).toContainText("Showing first and last 64 KB");
    expect(world.reads.get(readTexts)).toBe(1);

    const edit = step(page, "Edited src/runtime.rs");
    await edit.getByText("Edited src/runtime.rs").click();
    await expect(edit.locator("[data-line=added]")).toHaveText([
      "+    sort_by_time();",
      "+    dedup();",
    ]);
    await expect(edit.locator("[data-line=removed]")).toHaveText([
      "-    sort();",
    ]);
    await expect(edit).not.toContainText("Showing first and last 64 KB");

    for (const [line, notice] of [
      [
        "Ran ls papers",
        "Detailed input and output were deleted 30 days after the Task ended.",
      ],
      [
        "Read papers/paper-9.pdf",
        "Content was removed because its source material was withdrawn.",
      ],
    ]) {
      await step(page, line).getByText(line).click();
      await expect(step(page, line)).toContainText(notice);
      await expect(step(page, line).locator("pre")).toHaveCount(0);
    }
    // To keep them open asks for nothing twice.
    await catchUp(page);
    expect(world.reads.get(readTexts)).toBe(4);
  });

  test("a call that the server tells in two rows opens as one", async ({
    page,
    world,
  }) => {
    const shelf = watchedTask(world);
    const [last] = shelf.activities
      .filter(({ run_id }) => run_id === thirdRun)
      .slice(-1);
    const call = { run_id: thirdRun, harness_kind: "claude_code" } as const;
    shelf.activities.push(
      activity({
        ...call,
        id: uuid(2701),
        sequence: last.sequence + 1,
        label: "Terminal",
        status: "pending",
        started_at: minutes(-0.3),
        finished_at: null,
        payload: { toolCallId: "two", kind: "execute", has_content: true },
      }),
      activity({
        ...call,
        id: uuid(2702),
        sequence: last.sequence + 2,
        activity_kind: "tool_update",
        label: "Terminal",
        status: "failed",
        started_at: minutes(-0.2),
        payload: {
          toolCallId: "two",
          command_preview: "npm test",
          exit_code: 1,
          has_content: false,
        },
      }),
    );
    shelf.stepTexts[uuid(2701)] = {
      input_text: "npm test",
      output_text: "1 test failed",
    };
    await page.goto(historyOf(thirdRun));
    const line = step(page, "Ran npm test: failed (exit code 1)");
    await expect(line).toHaveCount(1);
    await line.getByText("Ran npm test").click();
    await expect(line).toContainText("1 test failed");
  });

  test("a step whose texts cannot be read says so, and comes back", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    world.failing.add(readTexts);
    await page.goto(historyOf(thirdRun));
    const edit = step(page, "Edited src/runtime.rs");
    await edit.getByText("Edited src/runtime.rs").click();
    await expect(edit.getByRole("alert")).toBeVisible();
    world.failing.clear();
    await edit.getByRole("button", { name: "Retry" }).click();
    await expect(edit).toContainText("sort_by_time");
    // Only what was kept has an address on the server.
    expect(Object.keys(world.shelves[sharedId].stepTexts)).toContain(
      steps.edit,
    );
  });

  test("a person stops it alone, and the others go on", async ({
    page,
    world,
  }) => {
    const [task] = watchedTask(world).tasks;
    await page.goto(historyOf(thirdRun));
    await actions(page, "Critic")
      .getByRole("button", { name: "Stop this Run" })
      .click();
    const dialog = page.getByRole("dialog", { name: "Stop Critic?" });
    await expect(dialog).toContainText("Work Claims are released");
    await expect(dialog).toContainText("Artifacts it published stay");
    expect(task.runs[2].phase).toBe("running");
    await dialog.getByRole("button", { name: "Stop this Run" }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.getByText("Critic was stopped")).toBeVisible();
    expect(task.runs.map(({ phase }) => phase)).toEqual([
      "running",
      "waiting_for_operation",
      "stopped",
      "running",
    ]);
    await expect(actions(page, "Critic")).toHaveCount(0);
  });

  test("a person has it done over by a new Run of the same Agent", async ({
    page,
    world,
  }) => {
    const [task] = watchedTask(world).tasks;
    await page.goto(historyOf(thirdRun));
    await actions(page, "Critic")
      .getByRole("button", { name: "Redo Run" })
      .click();
    const dialog = page.getByRole("dialog", { name: "Redo Critic?" });
    await expect(dialog).toContainText("doesn't take over the conversation");
    await dialog.getByRole("button", { name: "Redo Run" }).click();
    await expect(dialog).toHaveCount(0);
    const fresh = task.runs.at(-1)!;
    expect(fresh.agent_id).toBe(task.runs[2].agent_id);
    // What is open next is the Run that took over.
    await expect(page).toHaveURL(historyOf(fresh.id));
    await expect(details(page)).toContainText("Awaiting a free Worker");
  });

  test("a person asks it something in the conversation of the Task", async ({
    page,
    world,
  }) => {
    const shelf = watchedTask(world);
    await page.goto(historyOf(thirdRun));
    await actions(page, "Critic")
      .getByRole("button", { name: "Ask Agent" })
      .click();
    const dialog = page.getByRole("dialog", { name: "Ask Critic" });
    const thread = dialog.getByRole("log", { name: "Messages with Critic" });
    const input = dialog.getByRole("textbox", { name: "Message" });
    // What it said and what answers it, and nothing between others.
    await expect(thread.getByRole("article")).toHaveCount(4);
    await expect(thread).toContainText("@Reader 1 did you check the appendix?");
    await expect(thread).toContainText("Yes, it repeats table 2.");
    await expect(thread).not.toContainText("I read paper 2.");
    await expect(input).toBeFocused();
    await expect(input).toHaveAttribute("placeholder", "Message @Critic…");
    await input.pressSequentially("Which test fails?");
    await input.press("Shift+Enter");
    await input.pressSequentially("And why?");
    await input.press("Enter");
    const last = thread.getByRole("article").last();
    await expect(last).toContainText("You");
    await expect(last).toContainText(/@Critic.*Which test fails\?/);
    await expect(last).toBeInViewport();
    await expect(input).toHaveValue("");
    await expect(input).toBeFocused();
    await input.fill("Take your time.");
    await dialog.getByRole("button", { name: "Send" }).click();
    await expect(last).toContainText(/@Critic.*Take your time\./);
    await expect(input).toBeFocused();
    expect(
      sentTo(world, "POST /api/workspaces/:ws/tasks/:task/messages"),
    ).toEqual([
      { body: "Which test fails?\nAnd why?", recipient_run_ids: [thirdRun] },
      { body: "Take your time.", recipient_run_ids: [thirdRun] },
    ]);
    // Its answer arrives while the dialog stays open.
    shelf.messages.push(
      message({ id: uuid(160), from: thirdRun, body: "keeps_order fails." }),
    );
    await catchUp(page);
    await expect(last).toContainText("keeps_order fails.");
    await expect(last).toBeInViewport();
    await input.press("Escape");
    await expect(dialog).toHaveCount(0);
  });

  test("in Japanese, the dialog is a conversation as well", async ({
    page,
    world,
  }) => {
    const shelf = watchedTask(world);
    shelf.messages = [];
    await inJapanese(page);
    await page.goto(historyOf(thirdRun));
    await page.getByRole("button", { name: "本人に聞く" }).click();
    const dialog = page.getByRole("dialog", { name: "Critic に聞く" });
    const thread = dialog.getByRole("log", { name: "Critic とのやり取り" });
    await expect(thread).toContainText(
      "まだ Critic とのやり取りはありません。",
    );
    const input = dialog.getByRole("textbox", { name: "メッセージ" });
    await input.fill("どのテストが失敗しましたか？");
    await input.dispatchEvent("keydown", { key: "Enter", isComposing: true });
    await expect(input).toHaveValue("どのテストが失敗しましたか？");
    await input.press("ControlOrMeta+Enter");
    await expect(thread.getByRole("article")).toContainText([
      /^あなた.*@Critic.*どのテストが失敗しましたか？$/,
    ]);
    expect(
      sentTo(world, "POST /api/workspaces/:ws/tasks/:task/messages"),
    ).toEqual([
      { body: "どのテストが失敗しましたか？", recipient_run_ids: [thirdRun] },
    ]);
  });

  test("a link to a Run that joins later opens it once it is there", async ({
    page,
    world,
  }) => {
    const [task] = watchedTask(world).tasks;
    // There is a graph, and its details lie above it.
    await page.setViewportSize({ width: 800, height: 900 });
    const later = run({ id: uuid(3900), agent_id: task.runs[2].agent_id });
    await page.goto(historyOf(later.id));
    await expect(node(page, /^Reader 1/)).toBeVisible();
    await expect(page.getByRole("dialog")).toHaveCount(0);
    task.runs.push(later);
    task.updated_at = minutes(1);
    await catchUp(page);
    await expect(page.getByRole("dialog")).toContainText("Execution history");
    await page.keyboard.press("Escape");
    await expect(page.getByRole("dialog")).toHaveCount(0);
  });

  test("the judge can be stopped and never done over", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    await page.goto(historyOf(judgeRun));
    await expect(actions(page, "Goal Judge").getByRole("button")).toHaveText([
      "Stop this Run",
    ]);
  });

  test("nobody acts on a Run without a say in its Task", async ({
    page,
    world,
  }) => {
    watchedTask(world);
    signInAs(world, member);
    await page.goto(historyOf(thirdRun));
    await expect(history(page)).toBeVisible();
    await expect(actions(page, "Critic")).toHaveCount(0);
  });
});
