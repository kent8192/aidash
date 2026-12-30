/** What a Task waits for a person to settle, right above its message box. */
import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import {
  administrator,
  allowance,
  call,
  candidate,
  consent,
  detail,
  digest,
  firstRun,
  judgment,
  member,
  message,
  minutes,
  operation,
  owner,
  run,
  secondRun,
  sharedId,
  sharedTenant,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, sentTo, test as base } from "../workspace-fixture.ts";
import { signInAs, type Shelf } from "../workspace-server.ts";

const address = `/w/${sharedId}/tasks/${taskId}`;
const respond = "POST /api/workspaces/:ws/approvals/:approval/respond";
const say = "POST /api/workspaces/:ws/tasks/:task/messages";
/** A Task of Aki that three Agents work on. */
const test = base.extend<{ shelf: Shelf }>({
  shelf: async ({ world }, provide) => provide(busyTask(world)),
});
const card = (page: Page, name: string) => page.getByRole("region", { name });
const consentCard = (page: Page) => card(page, "Approve or reject call");
const allow = (page: Page) =>
  consentCard(page).getByRole("button", { name: "Approve call" });
const answers = (page: Page) =>
  page.getByRole("button", { name: /^(Allow this call|Deny)$/ });
/** The calls of the Task that nobody has to decide about any more. */
const decided = async (page: Page, count: number) => {
  await page.goto(`${address}?view=activity`);
  await page
    .getByRole("group", { name: "Show" })
    .getByRole("button", { name: /^Runs/ })
    .click();
  await page.getByText(`External call history (${count})`).click();
  return page.locator("details").filter({ hasText: "External call history" });
};

test.describe("consent", () => {
  test("covers one exact call, shown in full", async ({
    page,
    world,
    shelf,
  }) => {
    shelf.approvals.push(consent());
    await page.goto(address);
    for (const fact of [
      "It writes to a public repository.",
      "GitHub",
      "api.github.com",
      "issues.create",
      "example/papers",
      "Reader 1",
      '"title": "Paper 2 has the best evidence"',
      "Approval applies strictly to this exact call.",
    ])
      await expect(consentCard(page)).toContainText(fact);
    // Nothing here allows more than the one call.
    await expect(consentCard(page).getByRole("button")).toHaveText([
      "Reject",
      "Approve call",
    ]);
    await allow(page).click();
    await expect(page.getByText("Call approved.")).toBeVisible();
    await expect(consentCard(page)).toBeHidden();
    expect(world.requests).toEqual([
      {
        route: respond,
        body: { kind: "consent", decision: "approve", call: call() },
      },
    ]);
    await expect(await decided(page, 1)).toContainText(
      /Approved\s*issues\.create → example\/papers/,
    );
  });

  test("denied makes no call", async ({ page, world, shelf }) => {
    shelf.approvals.push(consent());
    await page.goto(address);
    await consentCard(page).getByRole("button", { name: "Reject" }).click();
    await expect(page.getByText("Call rejected and blocked.")).toBeVisible();
    expect(world.requests.at(-1)?.body).toMatchObject({ decision: "deny" });
    await expect(await decided(page, 1)).toContainText("Rejected");
  });

  test("cannot be given to a call that changed while someone read it", async ({
    page,
    world,
    shelf,
  }) => {
    const approval = consent();
    shelf.approvals.push(approval);
    await page.goto(address);
    await expect(allow(page)).toBeEnabled();
    const changed = call({
      target: "example/public",
      arguments_sha256: digest("9"),
    });
    Object.assign(approval, { call: changed, arguments: { title: "Changed" } });
    await catchUp(page);
    await expect(consentCard(page)).toContainText(
      "Call parameters changed during review (target, parameters).",
    );
    // The screen still shows what was read, and lets nobody answer it.
    await expect(consentCard(page)).toContainText("example/papers");
    await expect(allow(page)).toBeDisabled();
    await page.getByRole("button", { name: "Review updated call" }).click();
    await expect(consentCard(page)).toContainText("example/public");
    await expect(consentCard(page)).toContainText('"title": "Changed"');
    await allow(page).click();
    await expect(consentCard(page)).toBeHidden();
    expect(world.requests.map(({ body }) => body)).toEqual([
      { kind: "consent", decision: "approve", call: changed },
    ]);
  });

  test("that crosses with a change allows nothing", async ({ page, shelf }) => {
    const approval = consent();
    shelf.approvals.push(approval);
    await page.goto(address);
    await expect(allow(page)).toBeEnabled();
    Object.assign(approval, { call: call({ target: "example/public" }) });
    await allow(page).click();
    await expect(consentCard(page).getByRole("alert")).toBeVisible();
    await expect(consentCard(page)).toContainText(
      "Call parameters changed during review (target).",
    );
    expect(approval).toMatchObject({ status: "pending" });
  });

  test("is the Requester's or an administrator's to give", async ({
    page,
    world,
    shelf,
  }) => {
    shelf.approvals.push(consent());
    signInAs(world, member);
    await page.goto(address);
    await expect(consentCard(page)).toContainText(
      "It writes to a public repository.",
    );
    await expect(consentCard(page)).toContainText(
      "Only the Task Requester or a Tenant Administrator can decide on this call.",
    );
    await expect(answers(page)).toHaveCount(0);

    // Ren asks for the Task now, so Ren may answer, and so may Mio.
    shelf.tasks[0].requester_identity_id = member;
    await page.reload();
    await expect(allow(page)).toBeEnabled();
    signInAs(world, administrator);
    await page.reload();
    await allow(page).click();
    await expect(consentCard(page)).toBeHidden();
    expect(shelf.approvals[0]).toMatchObject({ status: "approved" });
  });

  test("that someone else gives or withdraws closes the question", async ({
    page,
    shelf,
  }) => {
    shelf.approvals.push(
      consent({ created_at: minutes(-9) }),
      consent({
        id: uuid(702),
        operation_id: uuid(712),
        call: call({ operation: "issues.comment" }),
      }),
    );
    await page.goto(address);
    // Whoever is at a card keeps it, so nothing else slips under the pointer.
    await consentCard(page).getByLabel("Parameters").click();
    Object.assign(shelf.approvals[0], { status: "denied" });
    await catchUp(page);
    await expect(consentCard(page)).toContainText(
      "This item was resolved while open. Rejected",
    );
    await expect(allow(page)).toBeDisabled();
    shelf.approvals.shift();
    await catchUp(page);
    await expect(consentCard(page)).toContainText(
      "It was withdrawn; no action is needed.",
    );
    await page.getByRole("button", { name: "Dismiss", exact: true }).click();
    await expect(consentCard(page)).toContainText("issues.comment");
    await expect(allow(page)).toBeEnabled();
  });
});

test.describe("a call without a clear outcome", () => {
  const unknown = (page: Page) => card(page, "Verify call outcome");
  const reference = (page: Page) =>
    page.getByLabel("External receipt ID or URL");
  const check = (page: Page) =>
    page.getByRole("button", { name: "Verify with provider" });

  test("takes a record at the service, not a person's word", async ({
    page,
    world,
    shelf,
  }) => {
    shelf.approvals.push(operation());
    await page.goto(address);
    await expect(unknown(page)).toContainText(
      "Because the remote service may have executed it, Aidash will not auto-retry.",
    );
    await expect(unknown(page)).toContainText(
      "manual claims of non-delivery cannot authorize a resend.",
    );
    // There is no way to claim that it was not sent, or to send it once more.
    await expect(unknown(page).getByRole("button")).toHaveText([
      "Halt dependent work",
      "Verify with provider",
    ]);
    const issue = (number: number) =>
      `https://github.com/example/papers/issues/${number}`;
    await reference(page).fill(issue(0));
    await check(page).click();
    await expect(unknown(page)).toContainText(
      "The provider could not confirm an outcome for that reference.",
    );
    await expect(reference(page)).toHaveValue(issue(0));
    expect(shelf.approvals[0]).toMatchObject({
      state: "dispatched_outcome_unknown",
      receipts: [],
    });

    world.lookUp = (known) => (known === issue(7) ? "succeeded" : null);
    await reference(page).fill(issue(7));
    await check(page).click();
    await expect(
      page.getByText("Outcome verified and recorded."),
    ).toBeVisible();
    await expect(unknown(page)).toBeHidden();
    expect(world.requests.map(({ body }) => body)).toEqual(
      [0, 7].map((number) => ({
        kind: "operation",
        operation_id: uuid(711),
        resolution: "attach_receipt",
        reference: issue(number),
      })),
    );
    const history = await decided(page, 1);
    await history.getByText("Completed", { exact: true }).click();
    await expect(history).toContainText("User-provided receipt: succeeded");
  });

  test("counts as not sent only when a record says so", async ({
    page,
    world,
    shelf,
  }) => {
    shelf.approvals.push(operation());
    world.lookUp = () => "not_sent";
    await page.goto(address);
    await reference(page).fill("req-1");
    await check(page).click();
    await expect(unknown(page)).toBeHidden();
    expect(shelf.approvals[0]).toMatchObject({
      state: "definitely_not_sent",
      receipts: [{ source: "person_supplied", supplied_by: owner }],
    });
    await expect(await decided(page, 1)).toContainText("Not dispatched");
  });

  test("can end the work behind it, and still be settled later", async ({
    page,
    world,
    shelf,
  }) => {
    shelf.approvals.push(operation());
    await page.goto(address);
    await page.getByRole("button", { name: "Halt dependent work" }).click();
    const confirm = page.getByRole("dialog", {
      name: "Halt work depending on this call?",
    });
    await expect(confirm).toContainText(
      "The operation stays marked as outcome-unknown without retrying",
    );
    await confirm.getByRole("button", { name: "Halt dependent work" }).click();
    await expect(page.getByText(/^Dependent work halted/)).toBeVisible();
    await expect(unknown(page)).toBeHidden();
    expect(sentTo(world, respond)).toEqual([
      { kind: "operation", operation_id: uuid(711), resolution: "stop" },
    ]);
    const history = await decided(page, 1);
    await history.getByText("Outcome unconfirmed").click();
    await expect(history).toContainText("Dependent work has been halted.");
    // Stopping once is enough.
    await expect(
      page.getByRole("button", { name: "Halt dependent work" }),
    ).toHaveCount(0);
    world.lookUp = () => "failed";
    await reference(page).fill("issue-7");
    await check(page).click();
    await expect(history).toContainText("Remote error");
  });

  test("still matters after the Task has ended", async ({ page, shelf }) => {
    shelf.approvals.push(operation(), consent());
    shelf.tasks[0].status = "stopped";
    await page.goto(address);
    await expect(unknown(page)).toBeVisible();
    await expect(consentCard(page)).toHaveCount(0);
    await expect(page.getByText("+1 more")).toHaveCount(0);
  });
});

test("of two calls for one action a person picks one, and still consents", async ({
  page,
  world,
  shelf,
}) => {
  const later = call({ arguments_sha256: digest("9") });
  shelf.approvals.push(
    operation({
      state: "payload_conflict",
      dispatched_at: null,
      conflicting: { call: later, arguments: { title: "Another title" } },
    }),
  );
  await page.goto(address);
  const pick = card(page, "Resolve conflicting calls");
  await expect(
    pick.getByRole("region", { name: "Option A (first proposed)" }),
  ).toContainText("Paper 2 has the best evidence");
  await expect(
    pick.getByRole("region", { name: "Option B (conflicting)" }),
  ).toContainText("Another title");
  await expect(pick).toContainText("nothing is dispatched until approved.");
  await pick
    .getByRole("button", {
      name: "Option B (conflicting): Select this version",
    })
    .click();
  await expect(
    page.getByText(
      "Version selected. Final approval is still required before dispatch.",
    ),
  ).toBeVisible();
  expect(world.requests.at(-1)?.body).toEqual({
    kind: "operation",
    operation_id: uuid(711),
    resolution: "pick_call",
    call: later,
  });
});

test("one card at a time, the oldest first, and the one somebody came for", async ({
  page,
  shelf,
}) => {
  const comment = consent({
    id: uuid(702),
    operation_id: uuid(712),
    call: call({ operation: "issues.comment" }),
    created_at: minutes(-1),
  });
  shelf.approvals.push(comment, operation(), consent());
  await page.goto(address);
  await expect(consentCard(page)).toContainText("issues.create");
  await expect(consentCard(page)).toContainText("+2 more");
  await page.getByRole("button", { name: "Next", exact: true }).click();
  await expect(card(page, "Verify call outcome")).toBeVisible();
  await expect(consentCard(page)).toHaveCount(0);
  await page.getByRole("button", { name: "Next", exact: true }).click();
  await expect(consentCard(page)).toContainText("issues.comment");

  await page.goto(`${address}?card=${comment.id}`);
  await expect(consentCard(page)).toContainText("issues.comment");
  await allow(page).click();
  await expect(consentCard(page)).toContainText("issues.create");
  await expect(consentCard(page)).toContainText("+1 more");
  // What the person came for is gone, and the rest is still here.
  await page.goto(`${address}?card=${uuid(799)}`);
  await expect(
    page.getByText("The item you navigated to has already been resolved."),
  ).toBeVisible();
  await expect(consentCard(page)).toContainText("issues.create");
});

test("a click meant for the card before answers nothing", async ({
  page,
  world,
  shelf,
}) => {
  shelf.approvals.push(consent({ created_at: minutes(-9) }));
  await page.goto(address);
  await expect(allow(page)).toBeEnabled();
  shelf.approvals.push(consent({ id: uuid(702), operation_id: uuid(712) }));
  await catchUp(page);
  await expect(consentCard(page)).toContainText("+1 more");
  // Two quick clicks at one place: the second finds another call there.
  await page.clock.pauseAt(world.now + 60_000);
  await allow(page).click();
  await expect(consentCard(page)).not.toContainText("+1 more");
  await expect(allow(page)).toBeDisabled();
  await page.clock.runFor(500);
  await expect(allow(page)).toBeEnabled();
  expect(sentTo(world, respond)).toHaveLength(1);
});

test.describe("a question of the Goal judge", () => {
  const question = (page: Page) => card(page, "Goal Judge needs your input");
  test.beforeEach(({ world }) => {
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
  });

  test("is answered in place, and talking about it settles nothing", async ({
    page,
    world,
  }) => {
    await page.goto(address);
    await expect(question(page)).toContainText(
      "Does a preprint count as a paper?",
    );
    await expect(question(page)).toContainText("The Goal does not say.");
    const box = page.getByRole("textbox", { name: "Message" });
    await box.fill("Let me think.");
    await page.getByRole("button", { name: /^Send ⌘/ }).click();
    await expect(page.getByRole("log")).toContainText("Let me think.");
    await catchUp(page);
    await expect(question(page)).toBeVisible();

    const kind = question(page).getByLabel("Response type");
    await expect(kind).toHaveValue("information");
    await question(page)
      .getByLabel("Response", { exact: true })
      .fill("Yes, count them.");
    await question(page).getByRole("button", { name: "Send response" }).click();
    await expect(page.getByText("Response sent.")).toBeVisible();
    await expect(question(page)).toBeHidden();
    expect(sentTo(world, say).at(-1)).toEqual({
      body: "Yes, count them.",
      response: { kind: "information", candidate_id: uuid(300) },
    });
    // The judge takes the submission up again; the answer completed nothing.
    await expect(
      page.getByRole("complementary").getByRole("article"),
    ).toContainText("Under review");
  });

  test("can be a matter of taste, or of another Goal, but never a yes", async ({
    page,
    world,
  }) => {
    await page.goto(address);
    // Nothing certifies the submission from here.
    await expect(question(page).getByRole("button")).toHaveText([
      "Revise Goal",
      "Send response",
    ]);
    await question(page)
      .getByLabel("Response type")
      .selectOption("Preference not specified in Goal");
    await question(page).getByLabel("Response", { exact: true }).fill("Yes.");
    await question(page).getByRole("button", { name: "Revise Goal" }).click();
    await page
      .getByRole("dialog", { name: "Revise Goal" })
      .getByRole("button", { name: "Close" })
      .click();
    // Looking at the Goal does not lose what was written.
    await question(page).getByRole("button", { name: "Send response" }).click();
    await expect(question(page)).toBeHidden();
    expect(sentTo(world, say)).toEqual([
      {
        body: "Yes.",
        response: { kind: "preference", candidate_id: uuid(300) },
      },
    ]);
  });
});

test("a Run that asked goes on with a reply to its question alone", async ({
  page,
  world,
  shelf,
}) => {
  const asked = message({
    id: uuid(160),
    from: secondRun,
    board_kind: "question",
    body: "May I leave out the appendix?",
    created_at: minutes(-2),
  });
  shelf.messages.push(asked);
  const waiting = shelf.tasks[0].runs[1];
  Object.assign(waiting, {
    phase: "waiting_for_human",
    wait_reason: "human_question",
  });
  await page.goto(address);
  const question = card(page, "Question from Reader 2");
  await expect(question).toContainText("May I leave out the appendix?");
  await expect(question).toContainText(
    "Only this Run is paused for your reply",
  );
  await question.getByLabel("Response", { exact: true }).fill("Yes, leave it.");
  await question.getByRole("button", { name: "Send response" }).click();
  await expect(question).toBeHidden();
  expect(sentTo(world, say)).toEqual([
    { body: "Yes, leave it.", reply_to_id: asked.id },
  ]);
  expect(waiting).toMatchObject({ phase: "ready", wait_reason: null });
});

test("what was answered stays away while its Run wakes up", async ({
  page,
  shelf,
}) => {
  shelf.messages.push(
    message({ id: uuid(160), from: secondRun, board_kind: "question" }),
  );
  // A server that needs a while to wake it.
  Object.defineProperty(shelf.tasks[0].runs[1], "wait_reason", {
    enumerable: true,
    get: () => "human_question",
    set: () => {},
  });
  await page.goto(address);
  const question = card(page, "Question from Reader 2");
  await question.getByLabel("Response", { exact: true }).fill("Go on.");
  await question.getByRole("button", { name: "Send response" }).click();
  await expect(question).toBeHidden();
  await catchUp(page);
  await expect(question).toBeHidden();
  // A Run that still waits after that did not get the answer.
  await catchUp(page);
  await expect(question).toBeVisible();
});

test("a Task that used up its limits goes on once more are allowed", async ({
  page,
  world,
}) => {
  const shelf = world.shelves[sharedId];
  shelf.tasks.push(
    detail({
      status: "waiting_for_human",
      started_judgment_attempts: 5,
      all_retired_review_rounds: 3,
    }),
  );
  const limit = card(page, "Task limit reached");
  signInAs(world, member);
  await page.goto(address);
  await expect(limit).toContainText("All 5 judgment attempts have been used.");
  await expect(limit).toContainText("All Participants have retired");
  await expect(limit).toContainText(
    "Only the Task Requester or a Tenant Administrator can submit a response.",
  );
  await expect(limit.getByRole("button")).toHaveCount(0);

  signInAs(world, owner);
  await page.reload();
  await expect(limit.getByLabel("Additional review rounds")).toHaveValue("3");
  await limit
    .getByLabel("Instructions for resuming")
    .fill("Check the appendix as well.");
  await limit.getByLabel("Additional judgment attempts").fill("2");
  await limit.getByRole("button", { name: "Resume Task" }).click();
  await expect(page.getByText("Task resumed.")).toBeVisible();
  await expect(limit).toBeHidden();
  // Every Agent hears of it, so it goes on the Board.
  expect(world.requests).toEqual([
    {
      route: say,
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
  expect(shelf.tasks[0]).toMatchObject({
    status: "active",
    max_judgment_attempts: 7,
    max_all_retired_review_rounds: 6,
  });
});

test.describe("a Budget without room", () => {
  const card_ = (page: Page) => card(page, "Budget limit reached");
  const parked = [
    run({ phase: "waiting_for_operation", wait_reason: "budget" }),
    run({
      id: secondRun,
      phase: "waiting_for_operation",
      wait_reason: "budget",
    }),
  ];
  const used = allowance({
    limit_nanocredits: 2_000_000_000,
    spent_nanocredits: 2_000_000_000,
    reserved_nanocredits: 0,
    judge_headroom_nanocredits: 0,
  });
  test.beforeEach(({ world }) => {
    const shelf = world.shelves[sharedId];
    shelf.tasks.push(
      detail({
        budget_limit_nanocredits: 2_000_000_000,
        runs: structuredClone(parked),
      }),
    );
    shelf.usage.tasks.push({
      ...used,
      task_id: taskId,
      title: "Compare three papers",
    });
  });
  const phases = (shelf: Shelf) =>
    shelf.tasks[0].runs.map(({ phase, wait_reason }) => [phase, wait_reason]);

  test("of the Task is raised right there, and its Runs go on", async ({
    page,
    world,
  }) => {
    await page.goto(address);
    await expect(card_(page)).toContainText(
      "Task budget cap (2.00 credits) has been reached. Runs are paused in place",
    );
    const limit = card_(page).getByLabel("New Task budget cap (credits)");
    // Room for as much again is what most Tasks need.
    await expect(limit).toHaveValue("4");
    await limit.fill("5");
    await card_(page).getByRole("button", { name: "Increase cap" }).click();
    await expect(
      page.getByText(
        "Budget increased. Paused Runs will resume automatically.",
      ),
    ).toBeVisible();
    await expect(card_(page)).toBeHidden();
    expect(world.requests).toEqual([
      {
        route: "PATCH /api/workspaces/:ws/tasks/:task",
        body: { budget_limit_nanocredits: 5_000_000_000 },
      },
    ]);
    expect(phases(world.shelves[sharedId])).toEqual([
      ["ready", null],
      ["ready", null],
    ]);
  });

  test("of the Workspace or the Tenant is named, and raised by those who may", async ({
    page,
    world,
  }) => {
    const shelf = world.shelves[sharedId];
    shelf.tasks[0].budget_limit_nanocredits = null;
    shelf.usage.tasks[0].limit_nanocredits = null;
    shelf.usage.workspace = { ...used };
    Object.assign(world.workspaces.find(({ id }) => id === sharedId) ?? {}, {
      monthly_budget_nanocredits: 2_000_000_000,
    });
    signInAs(world, member);
    shelf.tasks[0].requester_identity_id = member;
    await page.goto(address);
    await expect(card_(page)).toContainText(
      "Workspace monthly budget (2.00 credits) has been reached.",
    );
    // The Requester may raise the limit of their own Task, and no more.
    await expect(card_(page)).toContainText(
      "Ask a Tenant Administrator to raise this cap: Aki and Mio",
    );
    await expect(card_(page).getByRole("button")).toHaveCount(0);

    signInAs(world, administrator);
    await page.reload();
    await card_(page)
      .getByLabel("New Workspace monthly budget (credits)")
      .fill("9");
    await card_(page).getByRole("button", { name: "Increase cap" }).click();
    await expect(card_(page)).toBeHidden();
    expect(world.requests).toEqual([
      {
        route: "PATCH /api/workspaces/:ws",
        body: { monthly_budget_nanocredits: 9_000_000_000 },
      },
    ]);

    // The Tenant's own Budget can be the one in the way as well.
    const tenant = world.tenants.find(({ id }) => id === sharedTenant);
    Object.assign(tenant ?? {}, { monthly_budget_nanocredits: 2_000_000_000 });
    shelf.tasks[0].runs = structuredClone(parked);
    await page.reload();
    await card_(page)
      .getByLabel("New Tenant monthly budget (credits)")
      .fill("");
    await card_(page).getByRole("button", { name: "Increase cap" }).click();
    await expect(card_(page)).toBeHidden();
    expect(tenant).toMatchObject({ monthly_budget_nanocredits: null });
    expect(phases(shelf)[0]).toEqual(["ready", null]);
  });
});

test("cards that cannot be read say so, and the rest still works", async ({
  page,
  world,
  shelf,
}) => {
  shelf.approvals.push(consent());
  world.failing.add("GET /api/workspaces/:ws/approvals");
  await page.goto(address);
  await catchUp(page);
  const alert = page
    .getByRole("alert")
    .filter({ hasText: "Unable to load pending action items." });
  await expect(alert).toBeVisible();
  await expect(page.getByRole("log")).toContainText("I read paper 2.");
  world.failing.clear();
  await page.getByRole("button", { name: "Retry" }).click();
  await expect(allow(page)).toBeEnabled();
  await expect(alert).toBeHidden();
});

test("a Run is called by its name wherever it waits", async ({
  page,
  shelf,
}) => {
  shelf.approvals.push(consent({ run_id: firstRun }));
  await page.goto(address);
  await expect(consentCard(page).getByRole("definition")).toContainText([
    "issues.create",
    "example/papers",
    "api.github.com",
    "GitHub",
    "Reader 1",
  ]);
});
