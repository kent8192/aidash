/** One Task: what is said in it, its Goal, and what comes out of it. */
import type { Page } from "@playwright/test";
import { busyTask, endTask } from "../busy-task.ts";
import {
  artifact,
  candidate,
  claim,
  detail,
  digest,
  firstRun,
  goal,
  member,
  message,
  minutes,
  personalId,
  secondRun,
  sharedId,
  sharedTenant,
  taskId,
  thirdRun,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, sentTo, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";

const address = `/w/${sharedId}/tasks/${taskId}`;
const say = "POST /api/workspaces/:ws/tasks/:task/messages";
const log = (page: Page) =>
  page.getByRole("log", { name: "Task conversation" });
const said = (page: Page, text: string) =>
  log(page).getByRole("article").filter({ hasText: text });
const box = (page: Page) => page.getByRole("textbox", { name: "Message" });
const send = (page: Page) => page.getByRole("button", { name: /^Send/ });
const suggestions = (page: Page) =>
  page.getByRole("listbox", { name: "Mention suggestions" });
const pane = (page: Page) =>
  page.getByRole("complementary", { name: "Goal, outcomes & usage" });
const part = (page: Page, name: string) =>
  pane(page).getByRole("region", { name });
const showBoard = (page: Page) =>
  page
    .getByRole("group", { name: "Filter view" })
    .getByRole("button", { name: /^Board/ })
    .click();

test("people and Agents share one conversation", async ({ page, world }) => {
  const shelf = busyTask(world);
  await page.goto(address);
  // The request heads it as revision 1; nobody approves a plan.
  await expect(log(page).getByRole("article")).toHaveCount(10);
  await expect(log(page).getByRole("article").first()).toContainText(
    "Initial request (Goal rev 1)",
  );
  // A mention names its Run instead of showing an id.
  await expect(log(page)).toContainText(
    "@Reader 1 did you check the appendix?",
  );
  await expect(said(page, "Judge defect")).toContainText(
    "The answer leaves out paper 1.",
  );

  await box(page).fill("Please look at the sample sizes too.");
  await box(page).press("ControlOrMeta+Enter");
  await expect(said(page, "Please look at the sample sizes")).toHaveCount(1);
  await expect(box(page)).toHaveValue("");
  // `@` lists who can be meant, and each letter narrows it.
  await box(page).pressSequentially("@");
  await expect(suggestions(page).getByRole("option")).toHaveText([
    /^@Reader 1\s*00000031\s*Active$/,
    /^@Reader 2\s*00000032\s*Active$/,
    /^@Critic\s*00000033\s*Active$/,
    /^@question\s*Ask all active Agents a question$/,
    /^@everyone\s*Share an announcement on the Board$/,
  ]);
  await box(page).pressSequentially("cri");
  await expect(suggestions(page).getByRole("option")).toHaveCount(1);
  await box(page).press("Enter");
  await expect(box(page)).toHaveValue("");
  await expect(
    page.getByRole("button", { name: /Remove recipient Critic/ }),
  ).toBeVisible();
  await expect(suggestions(page)).toHaveCount(0);
  await box(page).pressSequentially("Check table 2.");
  await box(page).press("Enter");
  await expect(said(page, "Check table 2.")).toContainText("@Critic");
  await expect(box(page)).toHaveValue("");
  await box(page).pressSequentially("@que");
  await box(page).press("Tab");
  await expect(
    page.getByRole("button", { name: "Ask as question" }),
  ).toHaveAttribute("aria-pressed", "true");
  await box(page).pressSequentially("Which paper is the newest?");
  await send(page).click();
  await expect(said(page, "Which paper is the newest?")).toContainText(
    "Question",
  );
  await said(page, "Paper 3 has no control group")
    .getByRole("button", { name: "Reply to Critic" })
    .click();
  await expect(box(page)).toBeFocused();
  await expect(
    page.getByRole("button", { name: "Ask as question" }),
  ).toHaveCount(0);
  await box(page).fill("Good catch.");
  await send(page).click();
  await expect(said(page, "Good catch.")).toContainText(
    "Critic: Paper 3 has no control group.",
  );
  expect(sentTo(world, say)).toEqual([
    {
      body: "Please look at the sample sizes too.",
      board_kind: "announcement",
    },
    { body: "Check table 2.", recipient_run_ids: [thirdRun] },
    { body: "Which paper is the newest?", board_kind: "question" },
    { body: "Good catch.", reply_to_id: uuid(102) },
  ]);

  // What an Agent says next arrives by itself.
  shelf.messages.push(
    message({ id: uuid(150), from: secondRun, body: "Paper 2 is done." }),
  );
  await catchUp(page);
  await expect(said(page, "Paper 2 is done.")).toBeInViewport();
});

test("the keyboard and the mouse both pick whom a message is for", async ({
  page,
  world,
}) => {
  const [task] = busyTask(world).tasks;
  task.runs[1].phase = "stopped";
  await page.goto(address);
  const option = (name: string | RegExp) =>
    suggestions(page).getByRole("option", { name });
  // The button begins a word, wherever the caret is.
  await box(page).fill("Hello");
  await page.getByRole("button", { name: "Mention with @" }).click();
  await expect(box(page)).toHaveValue("Hello @");
  await expect(box(page)).toBeFocused();
  // Arrow keys wrap without offering retired Runs.
  await expect(option(/^@Reader 2/)).toHaveCount(0);
  await expect(option(/^@Reader 1/)).toHaveAttribute("aria-selected", "true");
  await box(page).press("ArrowUp");
  await expect(option(/^@everyone/)).toHaveAttribute("aria-selected", "true");
  await box(page).press("ArrowDown");
  await box(page).press("ArrowDown");
  await box(page).press("Enter");
  await expect(box(page)).toHaveValue("Hello ");
  // Names with spaces narrow on, and Escape leaves the text as it is.
  await box(page).pressSequentially("and @Reader ");
  await expect(suggestions(page).getByRole("option")).toHaveCount(1);
  await box(page).press("Escape");
  await expect(suggestions(page)).toHaveCount(0);
  await expect(box(page)).toHaveValue("Hello and @Reader ");
  await box(page).press("Backspace");
  await option(/^@Reader 1/).click();
  await expect(box(page)).toHaveValue("Hello and ");
  await expect(box(page)).toBeFocused();
  // Shift+Enter starts a line, and only Enter alone sends.
  await box(page).press("Shift+Enter");
  await box(page).pressSequentially("Compare notes.");
  expect(sentTo(world, say)).toEqual([]);
  await box(page).press("Enter");
  await expect(box(page)).toHaveValue("");
  // The same as a click: the next message is a question for all.
  const question = page.getByRole("button", { name: "Ask as question" });
  await question.click();
  await expect(question).toHaveAttribute("aria-pressed", "true");
  await box(page).fill("Anything open?");
  await send(page).click();
  await expect(said(page, "Anything open?")).toContainText("Question");
  await expect(question).toHaveAttribute("aria-pressed", "false");
  expect(sentTo(world, say)).toEqual([
    {
      body: "Hello and \nCompare notes.",
      recipient_run_ids: [thirdRun, firstRun],
    },
    { body: "Anything open?", board_kind: "question" },
  ]);
  // Every name in the conversation stands out as one.
  await expect(
    said(page, "Compare notes.").getByText("@Critic", { exact: true }),
  ).toBeVisible();
});

test("in Japanese, @ finds Agents and both handles", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "ja-JP"),
  );
  await page.goto(address);
  const input = page.getByRole("textbox", { name: "メッセージ" });
  const options = page
    .getByRole("listbox", { name: "メンション候補" })
    .getByRole("option");
  // Enter that ends a conversion belongs to the IME.
  await input.fill("こんにちは");
  await input.dispatchEvent("keydown", { key: "Enter", isComposing: true });
  await input.dispatchEvent("keydown", { key: "Enter", keyCode: 229 });
  await expect(input).toHaveValue("こんにちは");
  expect(sentTo(world, say)).toEqual([]);
  await input.fill("@質");
  await expect(options).toHaveText([/^@質問\s*稼働中の全エージェントに質問$/]);
  await input.press("Enter");
  await expect(input).toHaveValue("@質問 ");
  await input.pressSequentially("最新の論文は？");
  await input.press("Enter");
  await expect(input).toHaveValue("");
  await input.fill("@全");
  await input.press("Enter");
  await expect(input).toHaveValue("@全員 ");
  await input.pressSequentially("休憩します");
  await input.press("Enter");
  await expect(input).toHaveValue("");
  await input.fill("@Cri");
  await expect(options).toHaveText([/^@Critic\s*00000033\s*稼働中$/]);
  await input.press("Enter");
  await input.pressSequentially("表 2 を確認して");
  await input.press("Enter");
  await expect(page.getByRole("log", { name: "タスク会話" })).toContainText(
    /@Critic.*表 2 を確認して/,
  );
  expect(sentTo(world, say)).toEqual([
    { body: "最新の論文は？", board_kind: "question" },
    { body: "休憩します", board_kind: "announcement" },
    { body: "表 2 を確認して", recipient_run_ids: [thirdRun] },
  ]);
});

test("the Board is the same conversation without the small talk", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(address);
  await showBoard(page);
  await expect(log(page).getByRole("article")).toHaveCount(8);
  await expect(log(page)).not.toContainText("Yes, it repeats table 2.");
  // What is true now stands beside what was said then.
  await expect(said(page, "I read paper 2.")).toContainText(
    /Reader 2 \([34]:\d\d left\)/,
  );
  await expect(said(page, "Paper 3 has no control group")).toContainText(
    "v2 available",
  );
  await expect(said(page, "did you check the appendix?")).toContainText(
    "1 reply",
  );
  const kind = page.getByRole("combobox", { name: "Entry category" });
  await expect(kind.getByRole("option")).toHaveText([
    "All categories",
    "Announcement (1)",
    "Work Claim (1)",
    "Progress update (1)",
    "Finding (1)",
    "Handover (1)",
    "Question (1)",
    "Candidate submitted (1)",
    "Judge defect (1)",
  ]);
  await kind.selectOption("Handover (1)");
  await expect(log(page).getByRole("article")).toHaveText([
    /I leave the table of sample sizes/,
  ]);
});

test("a held piece of work shows its lease, its hard limit and who waits", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(address);
  await showBoard(page);
  await page.getByText("Active Work Claims (2)").click();
  const held = page
    .getByRole("listitem")
    .filter({ hasText: "paper paper-2.pdf" });
  await expect(held).toContainText(/Holder.*Reader 2/);
  await expect(held).toContainText(/Lease window\s*[34]:\d\d left/);
  await expect(held).toContainText(/30-min hard cap\s*2[67]:\d\d left/);
  await expect(held).toContainText("Next: Critic Reader 1");
  // Progress cannot carry this one past thirty minutes.
  await expect(
    page.getByRole("listitem").filter({ hasText: "paper paper-1.pdf" }),
  ).toContainText(
    "Final window — cannot be renewed past the 30-minute hard cap.",
  );

  // Progress renews the lease, and the holder's end hands the work on.
  const [first] = shelf.claims;
  Object.assign(first, { expires_at: minutes(5) });
  await catchUp(page);
  await expect(held).toContainText(/Lease window\s*4:\d\d left/);
  shelf.claims.splice(
    0,
    1,
    { ...first, released_at: minutes(0) },
    claim({
      id: uuid(203),
      holder_run_id: thirdRun,
      claim_generation: 2,
      waiting_run_ids: [firstRun],
    }),
  );
  await catchUp(page);
  await expect(held).toContainText(/Holder.*Critic/);
  await expect(held).toContainText("Next: Reader 1");
  // Whoever announced it then, the Board says who holds the work now.
  await expect(said(page, "I read paper 2.")).toContainText("Available");
});

test("a lease that runs out frees the work without another request", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  shelf.claims.splice(0, 2, claim({ expires_at: minutes(1) }));
  await page.goto(address);
  await showBoard(page);
  await page.getByText("Active Work Claims (1)").click();
  await page.clock.runFor(61_000);
  await expect(page.getByText("Active Work Claims (0)")).toBeVisible();
  await expect(page.getByText(/No active Work Claims right now/)).toBeVisible();
});

test("a long conversation opens at its end and keeps the place", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.tasks.push(detail());
  shelf.messages = Array.from({ length: 250 }, (_, index) =>
    message({
      id: uuid(10_000 + index),
      body: `Note ${index + 1}.`,
      created_at: minutes(index - 260),
    }),
  );
  await page.goto(address);
  await expect(log(page).getByRole("article")).toHaveCount(200);
  await expect(said(page, "Note 250.")).toBeInViewport();
  const earlier = page.getByRole("button", {
    name: "Load 50 older messages",
  });
  await earlier.scrollIntoViewIfNeeded();
  await expect(said(page, "Note 51.")).toBeInViewport();
  await earlier.click();
  await expect(log(page).getByRole("article")).toHaveCount(251);
  await expect(said(page, "Note 51.")).toBeInViewport();
  // Somebody who reads further up is not pulled away from it.
  shelf.messages.push(message({ id: uuid(10_250), body: "Note 251." }));
  await catchUp(page);
  await expect(said(page, "Note 251.")).toHaveCount(1);
  await expect(said(page, "Note 51.")).toBeInViewport();
  await page.getByRole("button", { name: "Scroll to latest" }).click();
  await expect(said(page, "Note 251.")).toBeInViewport();
});

test("only its own Agent replaces the submission being judged", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(address);
  const outcomes = part(page, "Deliverables & Artifacts");
  const card = (state: string) =>
    outcomes.getByRole("article").filter({ hasText: state });
  await expect(outcomes).toContainText(
    "Only Reader 1 can replace this active candidate during review.",
  );
  const judged = card("Under review");
  await judged.getByText("Proposed answer").click();
  await expect(judged).toContainText("The second paper has the best evidence.");
  await expect(judged).toContainText(/Judgment #2.*Evaluating/);
  await expect(outcomes).toContainText("Queue #1");
  await expect(card("Queued for review")).toContainText("Reader 2");
  // Nothing here lets a person certify, accept or replace a submission.
  await expect(
    page.getByRole("button", {
      name: /accept|approve|complete|replace|certify|override|good enough/i,
    }),
  ).toHaveCount(0);

  // The submitter replaces its own; the peer behind it keeps its place.
  const active = shelf.candidates.find(({ id }) => id === uuid(302));
  Object.assign(active ?? {}, { status: "superseded" });
  Object.assign(shelf.judgments[1], {
    state: "discarded",
    settled_at: minutes(0),
  });
  shelf.candidates.push(
    candidate({
      id: uuid(304),
      answer_text: "All three papers, compared.",
      created_at: minutes(-1),
    }),
  );
  await catchUp(page);
  await expect(outcomes).toContainText("Queue #1");
  await expect(card("Queued for review")).toContainText("Reader 2");
  await outcomes.getByText("Previous candidates (3)").click();
  await expect(card("Discarded (attempt counted)")).toContainText(
    "Replaced by a newer submission from the same Run",
  );
});

test("a defect says what is unmet, where, and how to see it", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(address);
  const outcomes = part(page, "Deliverables & Artifacts");
  await outcomes.getByText("Previous candidates (2)").click();
  const defect = outcomes
    .getByRole("listitem")
    .filter({ hasText: "Unmet requirement" });
  await expect(defect).toContainText("Compare all three papers.");
  await expect(
    defect.getByRole("button", { name: "comparison.md v1" }),
  ).toBeVisible();
  await expect(defect).toContainText(
    "Search comparison.md for paper 1: it is not there.",
  );
  await expect(defect).toContainText("Add paper 1 to the comparison.");
});

test("a met Goal adopts the submission, and the Task is over", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(address);
  const outcomes = part(page, "Deliverables & Artifacts");
  await expect(outcomes).toContainText("No Deliverable adopted yet.");
  endTask(shelf);
  await catchUp(page);
  const result = outcomes
    .getByRole("article")
    .filter({ hasText: "Accepted Deliverable" });
  await expect(result).toContainText("The second paper has the best evidence.");
  await expect(
    result.getByRole("button", { name: "comparison.md v2" }),
  ).toBeVisible();
  await result.getByText("Judgment rationale").click();
  await expect(result).toContainText("It compares all three papers.");
  await result.getByRole("button", { name: "Expand" }).click();
  await expect(
    page.getByRole("dialog", { name: "Accepted Deliverable" }),
  ).toContainText("The second paper has the best evidence.");
  await page.keyboard.press("Escape");
  await expect(page.getByText("Completed").first()).toBeVisible();
  // Nobody reads a message to a finished Task, and nothing restarts it.
  await expect(page.getByText(/^This Task is complete\./)).toBeVisible();
  await expect(page.getByText(/This Task is closed/)).toHaveCount(0);
  await expect(box(page)).toHaveCount(0);
  await expect(
    page.getByRole("button", { name: /^(Send|Revise Goal|Stop Task|Reply)/ }),
  ).toHaveCount(0);
});

test("a new Goal takes effect only when the Requester approves it", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(address);
  await said(page, "The answer leaves out paper 1.")
    .getByRole("button", { name: /^Message actions for/ })
    .click();
  await page
    .getByRole("button", { name: "Draft Goal revision from message" })
    .click();
  const revise = page.getByRole("dialog", { name: "Revise Goal" });
  await expect(revise).toContainText(
    "Nothing changes until you explicitly approve below.",
  );
  const text = revise.getByLabel("Goal statement", { exact: true });
  await expect(text).toHaveValue("The answer leaves out paper 1.");
  expect(world.requests).toEqual([]);
  await text.fill("Compare all three papers, paper 1 included.");
  await revise.getByRole("button", { name: "Approve as rev 2" }).click();
  await expect(revise).toBeHidden();
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/tasks/:task/goal",
      body: {
        text: "Compare all three papers, paper 1 included.",
        expected_revision: 1,
      },
    },
  ]);
  const section = part(page, "Goal");
  await expect(section).toContainText("Rev 2");
  await section.getByText("Revision history").click();
  await expect(section).toContainText("name the one with the best evidence");
  // What was submitted for revision 1 is no longer judged.
  const outcomes = part(page, "Deliverables & Artifacts");
  await expect(
    outcomes.getByText(`Previous candidates (${shelf.candidates.length})`),
  ).toBeVisible();
  await expect(
    outcomes.getByText(/Submitted against Goal rev 1, which was superseded/),
  ).toHaveCount(shelf.candidates.length);
});

test("a Goal that moved meanwhile has to be read again", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(address);
  await page.getByRole("button", { name: "Revise Goal" }).click();
  const revise = page.getByRole("dialog", { name: "Revise Goal" });
  const text = revise.getByLabel("Goal statement", { exact: true });
  const approve = revise.getByRole("button", { name: "Approve as rev 2" });
  await text.fill("My version.");
  const [task] = shelf.tasks;
  task.goals.push(goal({ revision: 2, text: "From another window." }));
  task.current_goal_revision = 2;
  await approve.click();
  await expect(revise).toContainText(
    "The Goal was revised while this dialog was open.",
  );
  await expect(approve).toBeDisabled();
  await expect(text).toHaveValue("My version.");
});

test("another Member follows and talks, but does not steer", async ({
  page,
  world,
}) => {
  busyTask(world);
  signInAs(world, member);
  await page.goto(address);
  await expect(part(page, "Goal")).toContainText(
    "Only the Task Requester can revise the Goal.",
  );
  await expect(
    page.getByRole("button", {
      name: /^(Revise Goal|Stop Task|Message actions for)/,
    }),
  ).toHaveCount(0);
  await box(page).fill("Hello from Ren");
  await send(page).click();
  await expect(said(page, "Hello from Ren")).toHaveCount(1);
});

test("stopping ends every Run and keeps what was published", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(address);
  await page.getByRole("button", { name: "Stop Task" }).click();
  const confirm = page.getByRole("dialog", { name: "Stop this Task?" });
  await expect(confirm).toContainText(
    "already-dispatched external calls aren't undone",
  );
  await confirm.getByRole("button", { name: "Stop Task" }).click();
  await expect(page.getByText(/This Task is closed/)).toBeVisible();
  const outcomes = part(page, "Deliverables & Artifacts");
  await expect(outcomes).toContainText(
    "closed without an accepted Deliverable",
  );
  await expect(
    outcomes.getByRole("button", { name: "book-skills v1" }),
  ).toBeVisible();
  expect(new Set(shelf.tasks[0].runs.map(({ phase }) => phase))).toEqual(
    new Set(["stopped"]),
  );
});

test("an exact Artifact version opens, downloads and never changes", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(address);
  const outcomes = part(page, "Deliverables & Artifacts");
  await outcomes
    .getByRole("button", { name: "comparison.md v2" })
    .last()
    .click();
  const viewer = page.getByRole("dialog", { name: "comparison.md" });
  await expect(viewer).toContainText("The second paper has the best evidence.");
  await viewer.getByText("Metadata").click();
  await expect(viewer).toContainText(digest("1"));
  const download = page.waitForEvent("download");
  await viewer.getByRole("button", { name: "Download" }).click();
  expect((await download).suggestedFilename()).toBe("comparison.md");
  await page.keyboard.press("Escape");
  await outcomes.getByText("1 prior version").click();
  await outcomes.getByRole("button", { name: "comparison.md v1" }).click();
  await expect(viewer).toContainText("A first draft.");
  await page.keyboard.press("Escape");
  // A folder that is a Plugin goes on to the Registry of the Tenant.
  await outcomes.getByRole("button", { name: "book-skills v1" }).click();
  await page.getByRole("link", { name: "Import as Plugin" }).click();
  await expect(page).toHaveURL(
    new RegExp(`/t/${sharedTenant}/registry\\?.*artifact=${uuid(501)}`),
  );
});

test("many Artifacts show their newest first and the rest on demand", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.tasks.push(detail());
  shelf.artifacts = Array.from({ length: 30 }, (_, index) =>
    artifact({
      id: uuid(20_000 + index),
      name: `page-${index + 1}.md`,
      created_at: minutes(index - 60),
    }),
  );
  await page.goto(address);
  const versions = part(page, "Deliverables & Artifacts").getByRole("button", {
    name: /^page-/,
  });
  await expect(versions).toHaveCount(8);
  await expect(versions.first()).toHaveText(/page-30\.md/);
  await page.getByRole("button", { name: "Show all (30)" }).click();
  await expect(versions).toHaveCount(30);
});

test("a Task shows what it used and how far it may scale", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  Object.assign(shelf.usage.tasks[0], { included_calls: 3 });
  await page.goto(address);
  const usage = part(page, "Usage");
  for (const fact of [
    /Spent\s*1\.25 credits/,
    /Included in plan\s*3 calls/,
    /Input tokens\s*120,000/,
    /Output tokens\s*8,000/,
  ])
    await expect(usage).toContainText(fact);
  await expect(usage).not.toContainText("Unknown");
  await expect(usage.getByRole("textbox")).toHaveCount(0);
  await usage.getByText("Runs & limits").click();
  await expect(usage).toContainText(/Max concurrency\s*8/);
  await expect(usage).toContainText(/Judgment attempts\s*2 \/ 5/);
});

test("on a phone the Goal and the outcomes are one button away", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(address);
  await expect(log(page)).toBeVisible();
  await expect(pane(page)).toHaveCount(0);
  await page.getByRole("button", { name: "Goal, outcomes & usage" }).click();
  const sheet = page.getByRole("dialog", {
    name: "Goal, outcomes & usage",
  });
  await expect(sheet.getByRole("region", { name: "Goal" })).toContainText(
    "Compare the three papers",
  );
  await expect(
    sheet.getByRole("region", { name: "Deliverables & Artifacts" }),
  ).toBeVisible();
});

test.describe("one person alone", () => {
  test.use({ start: "personal" });

  test("reads no names of people where there is only one", async ({
    page,
    world,
  }) => {
    world.shelves[personalId].tasks.push(
      detail({ workspace_id: personalId, runs: [] }),
    );
    await page.goto(`/w/${personalId}/tasks/${taskId}`);
    const section = part(page, "Goal");
    await expect(section).toContainText("Compare the three papers");
    await expect(section).not.toContainText("Agreed by");
  });
});
