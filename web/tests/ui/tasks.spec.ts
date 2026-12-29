import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import {
  candidate,
  claim,
  consent,
  detail,
  digest,
  file,
  firstRun,
  goal,
  judgeRun,
  judgment,
  member,
  message,
  minutes,
  owner,
  run,
  secondRun,
  sharedId,
  taskId,
  thirdRun,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";

const tasks = `/w/${sharedId}/tasks`;
const openTask = `${tasks}/${taskId}`;
const tab = (page: Page, name: string) =>
  page.getByRole("tab", { name, exact: true });
/** The part of a view under one heading. */
const under = (page: Page, heading: string) =>
  page
    .locator("section")
    .filter({ has: page.getByRole("heading", { name: heading }) })
    .last();

test("one request becomes the Goal and starts three equal Agents", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].files.push(file());
  await page.goto(tasks);
  await expect(page.getByText("No Tasks yet")).toBeVisible();
  await page.getByRole("link", { name: "New Task" }).click();
  const form = page.getByRole("dialog", { name: "New Task" });
  const start = form.getByRole("button", { name: "Start Task" });
  await expect(form.getByLabel("Agents at the start")).toHaveValue("3");
  await expect(start).toBeDisabled();
  await form
    .getByLabel("What should be done?")
    .fill("Compare three papers\nName the best evidence.");
  await form.getByLabel(/papers\/paper-1\.pdf/).check();
  await form.getByLabel("Spending limit in credits").fill("4");
  await start.click();
  await expect(
    page.getByRole("heading", {
      name: "Compare three papers Name the best evidence.",
      exact: true,
      level: 1,
    }),
  ).toBeVisible();
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/tasks",
      body: {
        request: "Compare three papers\nName the best evidence.",
        initial_participants: 3,
        budget_limit_nanocredits: 4_000_000_000,
        max_judgment_attempts: 5,
        input_file_ids: [uuid(600)],
      },
    },
  ]);
  // The request heads the conversation as revision 1; nobody approves a plan.
  const conversation = page.getByRole("log", { name: "Conversation" });
  await expect(conversation).toContainText("Request · Goal revision 1");
  await expect(conversation).toContainText("Name the best evidence.");
  const overview = page.getByRole("complementary", {
    name: "Goal, result and spending",
  });
  await expect(overview).toContainText("Revision 1");
  await expect(overview).toContainText("Nothing is adopted yet.");
  await tab(page, "Runs").click();
  await expect(page).toHaveURL(/view=runs/);
  await expect(page.getByRole("tabpanel").getByRole("article")).toHaveCount(3);
  await expect(
    page.getByText(/equal peer that chooses its own work/),
  ).toBeVisible();
});

test("a request survives a dialog closed by accident", async ({ page }) => {
  await page.goto(`${tasks}?new=true`);
  const request = page.getByLabel("What should be done?");
  await request.fill("A long request");
  await page.keyboard.press("Escape");
  await expect(request).toBeHidden();
  await page.getByRole("link", { name: "New Task" }).click();
  await expect(request).toHaveValue("A long request");
});

test("a Task cannot start before a model and an Agent exist", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  const { models } = shelf;
  Object.assign(shelf, { models: [], agents: [] });
  await page.goto(`${tasks}?new=true`);
  const form = page.getByRole("dialog", { name: "New Task" });
  await expect(form).toContainText("No model can run here yet.");
  // An Agent runs on a model, so nothing asks for one until a model is there.
  await expect(form).not.toContainText("No Agent is saved here yet");
  shelf.models = models;
  await page.reload();
  await expect(form).toContainText("No Agent is saved here yet");
  await expect(form).not.toContainText("No model can run here yet.");
  await form.getByLabel("What should be done?").fill("Compare three papers");
  await form.getByRole("button", { name: "Start Task" }).click();
  await expect(form.getByRole("alert")).toContainText("needs an Agent");
  await form.getByRole("link", { name: "Open Agents and Skills" }).click();
  await expect(page.getByText("No Agents yet")).toBeVisible();
});

test("people and Agents share one conversation", async ({ page, world }) => {
  const shelf = busyTask(world);
  await page.goto(openTask);
  const conversation = page.getByRole("log", { name: "Conversation" });
  await expect(conversation.getByRole("article")).toHaveCount(10);
  // A mention names its Run instead of showing an id.
  await expect(conversation).toContainText(
    "@Reader 1 did you check the appendix?",
  );
  await expect(conversation).toContainText("Defect found by the Goal judge");

  const box = page.getByLabel("Message", { exact: true });
  await box.fill("Please look at the sample sizes too.");
  await box.press("ControlOrMeta+Enter");
  await expect(conversation).toContainText(
    "Please look at the sample sizes too.",
  );
  await expect(box).toHaveValue("");
  await page
    .getByLabel("To", { exact: true })
    .selectOption("Critic, by mention");
  await box.fill("Check table 2.");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(conversation).toContainText("@Critic Check table 2.");
  await conversation
    .getByRole("article")
    .filter({ hasText: "Paper 3 has no control group" })
    .getByRole("button", { name: "Reply to Critic" })
    .click();
  await expect(box).toBeFocused();
  await box.fill("Good catch.");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(conversation).toContainText("Good catch.");
  expect(world.requests.map(({ body }) => body)).toEqual([
    {
      body: "Please look at the sample sizes too.",
      board_kind: "announcement",
    },
    { body: `@${thirdRun} Check table 2.` },
    { body: "Good catch.", reply_to_id: uuid(102) },
  ]);

  // What an Agent says next arrives by itself.
  shelf.messages.push(
    message({ id: uuid(150), from: secondRun, body: "Paper 2 is done." }),
  );
  await catchUp(page);
  await expect(conversation).toContainText("Paper 2 is done.");
});

test("the Board is the same conversation, by kind", async ({ page, world }) => {
  busyTask(world);
  await page.goto(`${openTask}?view=board`);
  for (const [lane, words] of [
    ["Announcement", "each of us takes one paper"],
    ["Finding", "Paper 3 has no control group"],
    ["Progress", "Pages 1 to 12"],
    ["Handover", "I leave the table"],
    ["Question", "@Reader 1 did you check the appendix?"],
    ["Candidate submitted", "the second paper has the best evidence"],
    ["Defect found by the Goal judge", "The answer leaves out paper 1."],
  ])
    await expect(under(page, lane)).toContainText(words);
  await expect(under(page, "Question")).toContainText("1 reply");
  // A finding cites version 1 of what has moved on since.
  await expect(under(page, "Finding")).toContainText("v2 is out");
  // An ordinary message is part of the conversation only.
  await expect(page.getByRole("tabpanel")).not.toContainText(
    "Yes, it repeats table 2.",
  );
});

test("a held piece of work shows its lease, its hard limit and who waits", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(`${openTask}?view=board`);
  const held = page
    .getByRole("listitem")
    .filter({ hasText: "paper paper-2.pdf" });
  await expect(held).toContainText("Reader 2");
  await expect(held).toContainText(/Lease\s*[34]:\d\d left/);
  await expect(held).toContainText(/30-minute limit\s*2[67]:\d\d left/);
  await expect(held).toContainText("Critic is next in line");
  await expect(held).toContainText("Reader 1");
  // Progress cannot carry this one past thirty minutes.
  await expect(
    page.getByRole("listitem").filter({ hasText: "paper paper-1.pdf" }),
  ).toContainText("Last lease: progress cannot extend it further.");

  // Progress renews the lease, and the holder's end hands the work on.
  const [first] = shelf.claims;
  Object.assign(first, { expires_at: minutes(5) });
  await catchUp(page);
  await expect(held).toContainText(/Lease\s*4:\d\d left/);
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
  await expect(held).toContainText(/Held by\s*Critic/);
  await expect(held).toContainText("Reader 1 is next in line");
  // Whoever announced it then, the Board says who holds the work now.
  await expect(under(page, "Exclusive work")).toContainText("Free to take");
});

test("a lease that runs out frees the work without another request", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  shelf.claims.splice(0, 2, claim({ expires_at: minutes(1) }));
  await page.goto(`${openTask}?view=board`);
  const held = page.getByRole("listitem").filter({ hasText: "paper-2.pdf" });
  await expect(held).toContainText("Reader 1");
  await page.clock.runFor(61_000);
  await expect(page.getByText(/Nobody holds exclusive work now/)).toBeVisible();
});

test("only its own Agent replaces the submission being judged", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(`${openTask}?view=candidates`);
  const judged = under(page, "Being judged");
  await expect(judged).toContainText(
    "Only Reader 1 can replace this submission while it is judged.",
  );
  await expect(judged).toContainText("The second paper has the best evidence.");
  await expect(judged).toContainText("Judgment 2");
  const queue = under(page, "Waiting for judgment");
  await expect(queue).toContainText("Number 1 in line");
  await expect(queue).toContainText("Reader 2");
  const earlier = under(page, "Earlier submissions");
  await expect(earlier).toContainText("Its Agent replaced it with a newer");
  // Nothing here lets a person certify, accept or replace a submission.
  await expect(
    page.getByRole("tabpanel").getByRole("button", {
      name: /accept|approve|complete|replace|certify|override/i,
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
  await expect(judged).toContainText("All three papers, compared.");
  await expect(queue).toContainText("Number 1 in line");
  await expect(queue).toContainText("Paper 2, and here is why.");
  await expect(earlier).toContainText("Discarded, still counted");
});

test("a defect says what is unmet, where, and how to see it", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(`${openTask}?view=candidates`);
  const defect = page
    .getByRole("listitem")
    .filter({ hasText: "Unmet condition" });
  await expect(defect).toContainText("Compare all three papers.");
  await expect(defect).toContainText("comparison.md");
  await expect(defect).toContainText(
    "Search comparison.md for paper 1: it is not there.",
  );
  await expect(defect).toContainText("Add paper 1 to the comparison.");
});

test("a met Goal adopts the submission as the Deliverable", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(openTask);
  const overview = page.getByRole("complementary");
  await expect(overview).toContainText("Nothing is adopted yet.");
  const [task] = shelf.tasks;
  const adopted = shelf.candidates.find(({ id }) => id === uuid(302));
  Object.assign(adopted ?? {}, { status: "accepted" });
  Object.assign(shelf.judgments[1], judgment({ id: uuid(401), number: 2 }), {
    candidate_id: uuid(302),
  });
  Object.assign(task, {
    status: "completed",
    deliverable_candidate_id: uuid(302),
    runs: task.runs.map((entry) => ({ ...entry, phase: "completed" })),
  });
  await catchUp(page);
  await expect(overview).toContainText(
    "The second paper has the best evidence.",
  );
  await expect(
    overview.getByRole("button", { name: /comparison\.md v2/ }),
  ).toBeVisible();
  await expect(page.getByText("Goal met").first()).toBeVisible();
  // Nobody reads a message to a finished Task, and nothing restarts it.
  await expect(page.getByText(/This Task has ended/)).toBeVisible();
  for (const name of ["Send", "Revise Goal", "Stop Task"])
    await expect(page.getByRole("button", { name })).toHaveCount(0);
});

test("the judge's question waits for the Requester, who cannot certify", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.tasks.push(detail({ status: "waiting_for_human" }));
  shelf.candidates.push(candidate({ status: "needs_human_decision" }));
  shelf.judgments.push(
    judgment({
      verdict: {
        verdict: "needs_human_decision",
        question: "Does a preprint count as a paper?",
        reason: "The Goal does not say.",
      },
    }),
  );
  await page.goto(openTask);
  const question = page
    .getByRole("status")
    .filter({ hasText: "The Goal judge needs an answer" });
  await expect(question).toContainText("Does a preprint count as a paper?");
  await expect(question).toContainText(
    "The answer settles the question, not the Goal",
  );
  await expect(question.getByRole("button")).toHaveText([
    "Answer",
    "Revise Goal",
  ]);
  // Talking about the question does not settle it.
  const conversation = page.getByRole("log", { name: "Conversation" });
  await page.getByLabel("Message", { exact: true }).fill("Let me think.");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(conversation).toContainText("Let me think.");
  await catchUp(page);
  await expect(question).toBeVisible();

  await question.getByRole("button", { name: "Answer" }).click();
  const dialog = page.getByRole("dialog", { name: "Answer the Goal judge" });
  await expect(dialog).toContainText("Does a preprint count as a paper?");
  await dialog
    .getByLabel("Your answer is")
    .selectOption("A choice of mine that the Goal leaves open");
  await dialog.getByLabel("Answer", { exact: true }).fill("Yes, count them.");
  await dialog.getByRole("button", { name: "Send answer" }).click();
  await expect(dialog).toBeHidden();
  await expect(question).toBeHidden();
  await expect(conversation).toContainText("Yes, count them.");
  expect(world.requests.at(-1)).toEqual({
    route: "POST /api/workspaces/:ws/tasks/:task/messages",
    body: {
      body: "Yes, count them.",
      response: { kind: "preference", candidate_id: uuid(300) },
    },
  });
  // The judge takes the submission up again; the answer completed nothing.
  await tab(page, "Candidates").click();
  await expect(under(page, "Being judged")).toContainText(
    "Only Reader 1 can replace this submission while it is judged.",
  );
});

test("a Task that used up its limits goes on once more are allowed", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].tasks.push(
    detail({
      status: "waiting_for_human",
      started_judgment_attempts: 5,
      all_retired_review_rounds: 3,
    }),
  );
  const paused = page
    .getByRole("status")
    .filter({ hasText: "This Task has used all 5 of its judgments." });
  const go = page.getByRole("button", { name: "Continue Task" });
  world.session = world.people[member];
  await page.goto(openTask);
  await expect(paused).toContainText("Every Agent left the Task");
  await expect(paused).toContainText(
    "Only the Requester or the Owner can continue it.",
  );
  await expect(go).toHaveCount(0);

  world.session = world.people[owner];
  await page.reload();
  await go.click();
  const dialog = page.getByRole("dialog", { name: "Continue the Task" });
  await expect(dialog.getByLabel("More look-again rounds")).toHaveValue("3");
  await dialog
    .getByLabel("What should happen next?")
    .fill("Check the appendix as well.");
  await dialog.getByLabel("More judgments").fill("2");
  await dialog.getByRole("button", { name: "Continue Task" }).click();
  await expect(dialog).toBeHidden();
  await expect(paused).toBeHidden();
  await expect(page.getByRole("complementary")).toContainText("5 / 7");
  // Every Agent hears of it, so it goes on the Board.
  expect(world.requests).toEqual([
    {
      route: "POST /api/workspaces/:ws/tasks/:task/messages",
      body: {
        body: "Check the appendix as well.",
        board_kind: "announcement",
        response: {
          kind: "continue",
          allow: { judgment_attempts: 2, review_rounds: 3 },
        },
      },
    },
  ]);
});

test("a new Goal takes effect only when the Requester approves it", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(openTask);
  await page
    .getByRole("article")
    .filter({ hasText: "The answer leaves out paper 1." })
    .getByRole("button", { name: "Use as Goal draft" })
    .click();
  const revise = page.getByRole("dialog", { name: "Revise the Goal" });
  await expect(revise).toContainText("Nothing changes until you approve it.");
  const text = revise.getByLabel("Goal", { exact: true });
  await expect(text).toHaveValue("The answer leaves out paper 1.");
  expect(world.requests).toEqual([]);
  await text.fill("Compare all three papers, paper 1 included.");
  await revise.getByRole("button", { name: "Approve as revision 2" }).click();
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
  const overview = page.getByRole("complementary");
  await expect(overview).toContainText("Revision 2");
  await expect(overview.getByText("Earlier revisions")).toBeVisible();
  // What was submitted for revision 1 is no longer judged.
  await tab(page, "Candidates").click();
  await expect(page.getByText(/Nothing is being judged now/)).toBeVisible();
  await expect(
    page.getByText(/Submitted for Goal revision 1, which has been replaced/),
  ).toHaveCount(shelf.candidates.length);
});

test("a Goal that moved meanwhile has to be read again", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  await page.goto(openTask);
  await page.getByRole("button", { name: "Revise Goal" }).click();
  const revise = page.getByRole("dialog", { name: "Revise the Goal" });
  await revise.getByLabel("Goal", { exact: true }).fill("My version.");
  const [task] = shelf.tasks;
  task.goals.push(goal({ revision: 2, text: "From another window." }));
  task.current_goal_revision = 2;
  await revise.getByRole("button", { name: "Approve as revision 2" }).click();
  await expect(revise).toContainText("Someone revised the Goal");
  await expect(
    revise.getByRole("button", { name: "Approve as revision 2" }),
  ).toBeDisabled();
  await expect(revise.getByLabel("Goal", { exact: true })).toHaveValue(
    "My version.",
  );
});

test("another Member follows and talks, but does not steer the Goal", async ({
  page,
  world,
}) => {
  busyTask(world);
  world.session = world.people[member];
  await page.goto(openTask);
  await expect(page.getByText("Compare three papers").first()).toBeVisible();
  for (const name of ["Revise Goal", "Stop Task", "Use as Goal draft"])
    await expect(page.getByRole("button", { name })).toHaveCount(0);
  await expect(
    page.getByText("Only the Requester changes the Goal."),
  ).toBeVisible();
  await page.getByLabel("Message", { exact: true }).fill("Hello from Ren");
  await page.getByRole("button", { name: "Send" }).click();
  await expect(page.getByRole("log")).toContainText("Hello from Ren");
});

test("stopping ends every Run and keeps what was published", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(openTask);
  await page.getByRole("button", { name: "Stop Task" }).click();
  const confirm = page.getByRole("dialog", { name: "Stop this Task?" });
  await expect(confirm).toContainText(
    "nothing takes back a call that already went out",
  );
  await confirm.getByRole("button", { name: "Stop Task" }).click();
  await expect(page.getByText(/This Task has ended/)).toBeVisible();
  await expect(page.getByRole("complementary")).toContainText(
    "ended without an accepted result",
  );
  await tab(page, "Artifacts").click();
  await expect(
    page.getByRole("button", { name: /comparison\.md v2/ }),
  ).toBeVisible();
});

test("an exact Artifact version opens, downloads and never changes", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(`${openTask}?view=artifacts`);
  await expect(
    page.getByText("A published version never changes."),
  ).toBeVisible();
  await page.getByRole("button", { name: /comparison\.md v2/ }).click();
  const viewer = page.getByRole("dialog", { name: "comparison.md" });
  await expect(viewer).toContainText("The second paper has the best evidence.");
  await viewer.getByText("Details").click();
  await expect(viewer).toContainText(digest("1"));
  const download = page.waitForEvent("download");
  await viewer.getByRole("button", { name: "Download" }).click();
  expect((await download).suggestedFilename()).toBe("comparison.md");
  await page.keyboard.press("Escape");
  await page.getByText("1 earlier version").click();
  await page.getByRole("button", { name: /comparison\.md v1/ }).click();
  await expect(viewer).toContainText("A first draft.");
});

test("a Run that lost its private files after a checkpoint says so", async ({
  page,
  world,
}) => {
  busyTask(world);
  await page.goto(`${openTask}?view=runs`);
  const card = (name: string) =>
    page
      .getByRole("article")
      .filter({ has: page.getByRole("heading", { name, exact: true }) });
  await expect(card("Critic")).toContainText("Restored with a gap");
  await expect(card("Critic")).toContainText(
    "Everything it published is intact.",
  );
  await expect(card("Reader 1")).toContainText(
    "Saved; a new Worker restores it",
  );
  await expect(card("Reader 2")).toContainText("Not saved yet");
  await expect(card("Goal judge")).toBeVisible();
});

test("the list separates what is open, waiting and finished", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].tasks.push(
    detail(),
    detail({
      id: uuid(21),
      title: "Ask Ren",
      status: "waiting_for_human",
      requester_identity_id: member,
    }),
    detail({ id: uuid(22), title: "Old work", status: "completed" }),
  );
  world.shelves[sharedId].approvals.push(consent());
  await page.goto(tasks);
  const rows = page.getByRole("main").getByRole("link");
  await expect(rows).toHaveCount(2);
  const show = page.getByRole("group", { name: "Show" });
  await show.getByRole("button", { name: /^Waiting for a person/ }).click();
  await expect(rows.filter({ hasText: "Ask Ren" })).toContainText("Ren");
  await expect(rows.filter({ hasText: "Compare three papers" })).toContainText(
    "1 decision waiting",
  );
  await show.getByRole("button", { name: /^Finished/ }).click();
  await expect(rows).toHaveText([/Old work/]);
  await show.getByRole("button", { name: /^All/ }).click();
  await page.getByLabel("Find a Task by its title").fill("compare");
  await expect(rows).toHaveText([/Compare three papers/]);
});

test("a stalled Run carries a warning, and ended ones are listed apart", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].tasks.push(
    detail({
      runs: [
        run({ stall_warned_at: minutes(-5) }),
        run({ id: judgeRun, role_kind: "goal_judge", phase: "completed" }),
      ],
    }),
  );
  await page.goto(`${openTask}?view=runs`);
  await expect(page.getByText(/No new progress; warned/)).toBeVisible();
  await expect(
    page.getByRole("heading", { name: "No longer working" }),
  ).toBeVisible();
  await expect(page.getByRole("complementary")).toContainText(
    "Nothing spent yet.",
  );
});
