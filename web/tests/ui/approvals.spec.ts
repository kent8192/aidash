import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import {
  call,
  consent,
  digest,
  member,
  minutes,
  operation,
  owner,
  sharedId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test as base } from "../workspace-fixture.ts";
import type { Shelf } from "../workspace-server.ts";

const approvals = `/w/${sharedId}/approvals`;
const RESPOND = "POST /api/workspaces/:ws/approvals/:approval/respond";
/** A test whose Shared Workspace has a Task that asks for decisions. */
const test = base.extend<{ shelf: Shelf }>({
  shelf: async ({ world }, provide) => provide(busyTask(world)),
});
const review = async (page: Page) => {
  await page.goto(approvals);
  await page
    .getByRole("button", { name: "Review: issues.create → example/papers" })
    .click();
  return page.getByRole("dialog").first();
};
const under = (page: Page, heading: string) =>
  page.locator("section").filter({
    has: page.getByRole("heading", { name: heading, exact: true, level: 2 }),
  });

test("consent covers one exact call, shown in full", async ({
  page,
  world,
  shelf,
}) => {
  shelf.approvals.push(consent());
  await page.goto(`/w/${sharedId}/tasks`);
  await page
    .getByRole("link", { name: "Approvals: 1 decision waiting" })
    .click();
  await page.getByRole("button", { name: /^Review/ }).click();
  const dialog = page.getByRole("dialog", { name: "Allow or deny a call" });
  for (const fact of [
    "It writes to a public repository.",
    "GitHub",
    "api.github.com",
    "issues.create",
    "example/papers",
    digest("d"),
    '"title": "Paper 2 has the best evidence"',
    "Compare three papers",
    "You allow this one call and nothing else.",
  ])
    await expect(dialog).toContainText(fact);
  await dialog.getByRole("button", { name: "Allow this call" }).click();
  await expect(page.getByText("Allowed this one call.")).toBeVisible();
  await expect(dialog).toBeHidden();
  expect(world.requests).toEqual([
    {
      route: RESPOND,
      body: { kind: "consent", decision: "approve", call: call() },
    },
  ]);
  await expect(page.getByText("Nothing waits for a decision")).toBeVisible();
  await expect(under(page, "Decided")).toContainText("Allowed");
});

test("denying makes no call", async ({ page, world, shelf }) => {
  shelf.approvals.push(consent());
  const dialog = await review(page);
  await dialog.getByRole("button", { name: "Deny" }).click();
  await expect(page.getByText("Denied. The call is not made.")).toBeVisible();
  expect(world.requests.at(-1)?.body).toMatchObject({ decision: "deny" });
  await expect(under(page, "Decided")).toContainText("Denied");
});

test("a call that changes while someone reads it cannot be allowed as read", async ({
  page,
  world,
  shelf,
}) => {
  const approval = consent();
  shelf.approvals.push(approval);
  const dialog = await review(page);
  await expect(
    dialog.getByRole("button", { name: "Allow this call" }),
  ).toBeVisible();
  const changed = call({
    target: "example/public",
    arguments_sha256: digest("9"),
  });
  Object.assign(approval, { call: changed, arguments: { title: "Changed" } });
  await catchUp(page);
  await expect(dialog).toContainText(
    "The call changed while you were reading: target, arguments.",
  );
  // The screen still shows what was read, and lets nobody answer it.
  await expect(dialog).toContainText("example/papers");
  await expect(
    dialog.getByRole("button", { name: /Allow this call|Deny/ }),
  ).toHaveCount(0);
  await dialog.getByRole("button", { name: "Read the new call" }).click();
  await expect(dialog).toContainText("example/public");
  await expect(dialog).toContainText('"title": "Changed"');
  await dialog.getByRole("button", { name: "Allow this call" }).click();
  await expect(dialog).toBeHidden();
  expect(world.requests.map(({ body }) => body)).toEqual([
    { kind: "consent", decision: "approve", call: changed },
  ]);
});

test("an answer that crosses with a change allows nothing", async ({
  page,
  shelf,
}) => {
  const approval = consent();
  shelf.approvals.push(approval);
  const dialog = await review(page);
  Object.assign(approval, { call: call({ target: "example/public" }) });
  await dialog.getByRole("button", { name: "Allow this call" }).click();
  await expect(dialog.getByRole("alert")).toBeVisible();
  await expect(dialog).toContainText(
    "The call changed while you were reading: target.",
  );
  expect(approval.status).toBe("pending");
});

test("an unknown outcome takes a record at the service, not a person's word", async ({
  page,
  world,
  shelf,
}) => {
  shelf.approvals.push(operation());
  const dialog = await review(page);
  await expect(dialog).toContainText(
    "The service may have acted on it, so nothing sends it again.",
  );
  await expect(dialog).toContainText(
    "Saying that nothing was sent is not enough.",
  );
  // There is no way to claim that it was not sent, or to send it once more.
  await expect(dialog.getByRole("button")).toHaveText([
    "Stop dependent work",
    "Check at the service",
    "Close",
  ]);
  const reference = dialog.getByLabel("ID or address at the service");
  await reference.fill("https://github.com/example/papers/issues/0");
  await dialog.getByRole("button", { name: "Check at the service" }).click();
  await expect(dialog).toContainText(
    "The service did not confirm an outcome for this reference",
  );
  await expect(reference).toHaveValue(
    "https://github.com/example/papers/issues/0",
  );
  expect(shelf.approvals[0]).toMatchObject({
    state: "dispatched_outcome_unknown",
    receipts: [],
  });

  world.lookUp = (known) => (known.endsWith("/7") ? "succeeded" : null);
  await reference.fill("https://github.com/example/papers/issues/7");
  await dialog.getByRole("button", { name: "Check at the service" }).click();
  await expect(
    page.getByText("The service confirmed the outcome."),
  ).toBeVisible();
  expect(world.requests.map(({ body }) => body)).toEqual(
    [0, 7].map((issue) => ({
      kind: "operation",
      operation_id: uuid(711),
      resolution: "attach_receipt",
      reference: `https://github.com/example/papers/issues/${issue}`,
    })),
  );
  const decided = under(page, "Decided");
  await decided.getByText("Succeeded", { exact: true }).click();
  await expect(decided).toContainText("Reference a person gave: succeededYou");
});

test("only a record that says so settles a call as not sent", async ({
  page,
  world,
  shelf,
}) => {
  shelf.approvals.push(operation());
  world.lookUp = () => "not_sent";
  const dialog = await review(page);
  await dialog.getByLabel("ID or address at the service").fill("req-1");
  await dialog.getByRole("button", { name: "Check at the service" }).click();
  await expect(under(page, "Decided")).toContainText("Not sent");
  expect(shelf.approvals[0]).toMatchObject({
    state: "definitely_not_sent",
    receipts: [{ source: "person_supplied", supplied_by: owner }],
  });
});

test("stopping dependent work settles nothing and sends nothing again", async ({
  page,
  world,
  shelf,
}) => {
  shelf.approvals.push(operation());
  const dialog = await review(page);
  await dialog.getByRole("button", { name: "Stop dependent work" }).click();
  const confirm = page.getByRole("dialog", {
    name: "Stop the work that depends on this call?",
  });
  await expect(confirm).toContainText(
    "The call itself stays recorded as unknown, nothing sends it again",
  );
  await confirm.getByRole("button", { name: "Stop dependent work" }).click();
  await expect(page.getByText(/^Stopped the work/)).toBeVisible();
  expect(world.requests).toEqual([
    {
      route: RESPOND,
      body: {
        kind: "operation",
        operation_id: uuid(711),
        resolution: "stop",
      },
    },
  ]);
  const decided = under(page, "Decided");
  await decided.getByText("Outcome unknown").click();
  await expect(decided).toContainText("Dependent work stopped.");
  // A record can still settle it, and stopping once is enough.
  await decided.getByRole("button", { name: "Add a reference" }).click();
  await expect(
    page.getByRole("button", { name: "Stop dependent work" }),
  ).toHaveCount(0);
  world.lookUp = () => "failed";
  await page.getByLabel("ID or address at the service").fill("issue-7");
  await page.getByRole("button", { name: "Check at the service" }).click();
  await expect(decided).toContainText("Failed at the service");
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
  await page.goto(approvals);
  await page.getByRole("button", { name: /^Review/ }).click();
  const dialog = page.getByRole("dialog", {
    name: "Choose between two calls",
  });
  await expect(
    dialog.getByRole("region", { name: "Proposed first" }),
  ).toContainText("Paper 2 has the best evidence");
  await expect(
    dialog.getByRole("region", { name: "Proposed later" }),
  ).toContainText("Another title");
  await expect(dialog).toContainText("Choosing sends nothing");
  await dialog
    .getByRole("button", { name: "Proposed later: Go on with this one" })
    .click();
  await expect(
    page.getByText("Aidash asks for consent before it sends anything."),
  ).toBeVisible();
  expect(world.requests.at(-1)?.body).toEqual({
    kind: "operation",
    operation_id: uuid(711),
    resolution: "pick_call",
    call: later,
  });
});

test("the Task's Requester or the Owner answers, and nobody else", async ({
  page,
  world,
  shelf,
}) => {
  shelf.approvals.push(consent());
  world.session = world.people[member];
  const dialog = await review(page);
  await expect(dialog).toContainText("It writes to a public repository.");
  await expect(dialog).toContainText(
    "Only the Requester of the Task or the Workspace's Owner can answer.",
  );
  await expect(
    dialog.getByRole("button", { name: /Allow this call|Deny/ }),
  ).toHaveCount(0);

  // Ren asks for the Task now, so Ren may answer, and so may the Owner.
  shelf.tasks[0].requester_identity_id = member;
  await page.reload();
  await page.getByRole("button", { name: /^Review/ }).click();
  await expect(
    dialog.getByRole("button", { name: "Allow this call" }),
  ).toBeVisible();
  world.session = world.people[owner];
  await page.reload();
  await page.getByRole("button", { name: /^Review/ }).click();
  await dialog.getByRole("button", { name: "Allow this call" }).click();
  await expect(dialog).toBeHidden();
});

test("a request that is withdrawn or answered elsewhere closes the question", async ({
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
  const dialog = await review(page);
  Object.assign(shelf.approvals[0], { status: "denied" });
  await catchUp(page);
  await expect(dialog).toContainText(
    "This was settled while you were reading. Denied",
  );
  shelf.approvals.shift();
  await catchUp(page);
  await expect(dialog).toContainText("This request was withdrawn.");
  await expect(
    dialog.getByRole("button", { name: /Allow this call|Deny/ }),
  ).toHaveCount(0);
});

test("a Task says that its calls wait, and leads to them", async ({
  page,
  shelf,
}) => {
  shelf.approvals.push(consent(), operation());
  await page.goto(`/w/${sharedId}/tasks/${shelf.tasks[0].id}`);
  await expect(
    page.getByText("2 external calls of this Task wait for a decision."),
  ).toBeVisible();
  await page.getByRole("link", { name: "Open approvals" }).click();
  await expect(page).toHaveURL(approvals);
  await expect(page.getByRole("button", { name: /^Review/ })).toHaveCount(2);
});
