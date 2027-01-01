/** Everything that waits for one person, from every place they are in. */
import type { Page } from "@playwright/test";
import { busyTask } from "../busy-task.ts";
import {
  consent,
  detail,
  duty,
  member,
  minutes,
  operation,
  personalId,
  sharedId,
  sharedTenant,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { catchUp, expect, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";

const rows = (page: Page) => page.locator("#main").getByRole("link");
const inRail = (page: Page) =>
  page
    .getByRole("navigation", { name: "Primary navigation" })
    .getByRole("link", { name: /^Inbox/ });

test.describe("with something of every kind", () => {
  test.use({ start: "furnished" });

  test("shows it oldest first, with its Task, place and age alone", async ({
    page,
  }) => {
    await page.goto("/inbox");
    await expect(inRail(page)).toHaveAccessibleName(
      "Inbox: 4 items need attention",
    );
    await expect(rows(page)).toHaveText([
      /^slackReconnection required/,
      /^Answer mentionsDuty requires reviewResearch/,
      /^Compare three papersExternal call approvalResearch5 minutes ago$/,
      /^Compare three papersExternal call approvalResearch4 minutes ago$/,
    ]);
    // A list is no place to decide: it neither shows a call nor allows it.
    await expect(page.locator("#main")).not.toContainText("issues.create");
    await expect(page.locator("#main").getByRole("button")).toHaveCount(0);
  });

  test("opens the exact thing", async ({ page }) => {
    for (const [name, address, there] of [
      [
        /^slack/,
        `/t/${sharedTenant}/registry?kind=connections&item=${uuid(43)}`,
        page.getByRole("button", { name: "slack", expanded: true }),
      ],
      [
        /^Answer mentions/,
        `/w/${sharedId}/duties?duty=${uuid(1201)}`,
        page.locator("article[aria-current]", { hasText: "Answer mentions" }),
      ],
      [
        /4 minutes ago$/,
        `/w/${sharedId}/tasks/${taskId}?card=${uuid(701)}`,
        page.getByRole("region", { name: "Verify call outcome" }),
      ],
    ] as const) {
      await page.goto("/inbox");
      await rows(page).filter({ hasText: name }).click();
      await expect(page).toHaveURL(address);
      await expect(there).toBeVisible();
    }
  });

  test("has news by itself, and forgets what was answered", async ({
    page,
    world,
  }) => {
    const shelf = world.shelves[sharedId];
    await page.goto("/inbox");
    await expect(rows(page)).toHaveCount(4);
    shelf.approvals.push(consent({ id: uuid(702), created_at: minutes(1) }));
    await catchUp(page);
    await expect(rows(page)).toHaveCount(5);
    await rows(page).last().click();
    await page.getByRole("button", { name: "Approve call" }).click();
    await expect(page.getByText("Call approved.")).toBeVisible();
    await inRail(page).click();
    await expect(rows(page)).toHaveCount(4);
  });
});

test("a Member finds only what they themselves can answer", async ({
  page,
  world,
}) => {
  const shelf = busyTask(world);
  shelf.approvals.push(consent(), operation());
  world.registries[sharedTenant].connections[0].state = "needs_reconnection";
  shelf.tasks.push(
    detail({ id: uuid(21), title: "Ren's own", requester_identity_id: member }),
  );
  shelf.approvals.push(consent({ id: uuid(702), task_id: uuid(21) }));
  signInAs(world, member);
  await page.goto("/inbox");
  await expect(rows(page)).toHaveText([/^Ren's own/]);
  await expect(inRail(page)).toHaveAccessibleName(
    "Inbox: 1 item needs attention",
  );
});

test.describe("one person with one Workspace", () => {
  test.use({ start: "personal" });

  test("reads no names of places, and that nothing waits", async ({
    page,
    world,
  }) => {
    await page.goto("/inbox");
    await expect(page.getByText("You're all caught up")).toBeVisible();
    await expect(inRail(page)).toHaveAccessibleName("Inbox");
    world.shelves[personalId].duties.push(duty({ workspace_id: personalId }));
    await catchUp(page);
    await expect(rows(page)).toHaveText([
      /^Weekly reading listDuty requires review\d+ days? ago$/,
    ]);
  });
});

test("a Requester edits the proposed Goal before creating an independent Task", async ({
  page,
}) => {
  const id = uuid(9001);
  let pending = true;
  await page.route("**/api/inbox", (route) =>
    route.fulfill({
      json: pending
        ? {
            total: 1,
            items: [
              {
                id,
                kind: "task_proposal",
                workspace_id: sharedId,
                tenant_id: sharedTenant,
                task_id: taskId,
                summary: "Check invoices",
                workspace_label: "Research",
                task_title: "Collect receipts",
                created_at: minutes(-2),
                run_id: null,
                alert_kind: null,
              },
            ],
          }
        : { total: 0, items: [] },
    }),
  );
  const endpoint = "**/tasks/" + taskId + "/proposals/" + id;
  await page.route(endpoint, (route) => {
    if (route.request().method() === "GET")
      return route.fulfill({
        json: {
          reason: "New invoice",
          start: {
            title: "Check invoices",
            request: "Check payment",
            initial_participants: 1,
            max_concurrency: 3,
          },
        },
      });
    pending = false;
    return route.fulfill({ json: { task: uuid(9002) } });
  });
  await page.goto("/inbox");
  await page.getByRole("button", { name: /Check invoices/ }).click();
  const modal = page.getByRole("dialog");
  await modal.getByLabel("Goal").fill("Verify payment terms");
  const posted = page.waitForRequest(
    (req) => req.method() === "POST" && req.url().endsWith("/proposals/" + id),
  );
  await modal.getByRole("button", { name: "Create Task" }).click();
  expect((await posted).postDataJSON()).toMatchObject({
    request: "Verify payment terms",
    initial_participants: 1,
    max_concurrency: 3,
  });
  await expect(modal).toBeHidden();
  await expect(page.getByText("You're all caught up")).toBeVisible();
});
