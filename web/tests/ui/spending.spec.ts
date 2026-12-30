/** What was spent, and the limits of the Tenant, its Workspaces and Tasks. */
import type { Page } from "@playwright/test";
import {
  allowance,
  attempt,
  member,
  minutes,
  owner,
  personalTenant,
  sharedId,
  sharedTenant,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { expect, sentTo, test } from "../workspace-fixture.ts";
import { restrictedId } from "../furnished-world.ts";
import { signInAs } from "../workspace-server.ts";

const spending = `/t/${sharedTenant}/spending`;
const section = (page: Page, title: string) =>
  page.locator("section", {
    has: page.getByRole("heading", { name: title, exact: true }),
  });

test("the month keeps apart what is settled, reserved and held for the judge", async ({
  page,
  world,
}) => {
  const { usage } = world.shelves[sharedId];
  const workspace = world.workspaces.find(({ id }) => id === sharedId)!;
  workspace.monthly_budget_nanocredits = 40_000_000_000;
  usage.workspace = allowance({
    spent_nanocredits: 11_000_000_000,
    reserved_nanocredits: 2_000_000_000,
    judge_headroom_nanocredits: 4_000_000_000,
  });
  usage.tasks = [
    {
      ...allowance({
        limit_nanocredits: 5_000_000_000,
        spent_nanocredits: 1_000_000_000,
        reserved_nanocredits: 500_000_000,
        judge_headroom_nanocredits: 500_000_000,
      }),
      task_id: taskId,
      title: "Compare three papers",
    },
  ];
  usage.attempts = [
    attempt(),
    attempt({
      attempt_id: uuid(1301),
      purpose: "dreaming",
      state: "rejected",
      actual_nanocredits: 0,
      created_at: minutes(-14),
    }),
    attempt({
      attempt_id: uuid(1302),
      purpose: "judgment",
      state: "dispatched",
      actual_nanocredits: null,
      settled_at: null,
      created_at: minutes(-16),
    }),
    attempt({
      attempt_id: uuid(1303),
      state: "unknown",
      actual_nanocredits: null,
      settled_at: null,
      created_at: minutes(-90),
    }),
  ];
  await page.goto(spending);
  const month = section(page, "Monthly spend: Research");
  // 40 less the 11 that are settled, 2 on their way and 4 for the judge.
  for (const fact of [
    /Available for work\s*23.00 credits/,
    /Budget cap\s*40.00 credits/,
    /Settled spend\s*11.00 credits/,
    /In-flight reservation\s*2.00 credits/,
    /Reserved for Goal Judge\s*4.00 credits/,
  ])
    await expect(month).toContainText(fact);
  const byTask = section(page, "Spend by Task");
  await expect(byTask).toContainText("1.00 / 5.00 credits");
  await byTask.getByText("Reservation & headroom breakdown").click();
  await expect(byTask).toContainText(/Available for work\s*3.00 credits/);
  // The ledger is folded away. What is still open comes first in it, although
  // it is the oldest.
  const calls = page.locator("#main").getByRole("row");
  await expect(calls).toHaveCount(0);
  await page.getByText("Model dispatch log (4)").click();
  await expect(calls.nth(1)).toContainText(/Goal Judge.*Reserved/);
  await expect(calls.nth(2)).toContainText(/Execution.*—.*Outcome unconfirmed/);
  await expect(calls.nth(3)).toContainText(/Dreaming.*Not dispatched/);
  await expect(calls.nth(4)).toContainText(/Execution.*Settled/);
});

test.describe("a Tenant with two Workspaces", () => {
  test.use({ start: "furnished" });

  test("sets a limit for all of them and a lower one for each", async ({
    page,
    world,
  }) => {
    await page.goto(spending);
    await page.getByLabel("Monthly credits").fill("60");
    await page.getByRole("button", { name: "Update Budget" }).click();
    await expect(section(page, "Current billing period")).toContainText(
      /Budget cap\s*60.00 credits/,
    );
    const save = page.getByRole("button", {
      name: "Save limit for Peer review",
    });
    const limit = page.getByLabel("Monthly limit for Peer review");
    await expect(save).toBeDisabled();
    await limit.fill("80");
    await expect(page.getByRole("status")).toContainText([
      "Exceeds the Tenant Budget, which will trigger first.",
    ]);
    await limit.fill("12.5");
    await expect(page.getByText(/^Exceeds the Tenant/)).toHaveCount(0);
    await save.click();
    await expect(save).toBeDisabled();
    // Taking a limit away is not the same as a limit of nothing.
    await page.getByLabel("Monthly limit for Research").fill("");
    await page.getByRole("button", { name: "Save limit for Research" }).click();
    await expect(section(page, "Monthly spend: Research")).not.toContainText(
      "10.00 credits",
    );
    expect(world.requests).toEqual([
      {
        route: "PATCH /api/tenants/:tenant",
        body: { monthly_budget_nanocredits: 60_000_000_000 },
      },
      {
        route: "PATCH /api/workspaces/:ws",
        body: { monthly_budget_nanocredits: 12_500_000_000 },
      },
      {
        route: "PATCH /api/workspaces/:ws",
        body: { monthly_budget_nanocredits: null },
      },
    ]);
  });

  test("shows the calls of one Workspace at a time, once joined", async ({
    page,
    world,
  }) => {
    await page.goto(`${spending}?workspace=${restrictedId}`);
    // Its Budget is open to an administrator, its Tasks are not.
    await expect(section(page, "Monthly spend: Research")).toBeVisible();
    await expect(page.getByLabel("Inspect Workspace")).toHaveCount(0);
    world.shelves[restrictedId].joined.push(owner);
    await page.reload();
    await expect(section(page, "Monthly spend: Peer review")).toBeVisible();
    await page.getByLabel("Inspect Workspace").selectOption("Research");
    await expect(section(page, "Monthly spend: Research")).toBeVisible();
    await expect(page).toHaveURL(new RegExp(`workspace=${sharedId}`));
  });

  test("shows a Member their Workspaces and no Budget to change", async ({
    page,
    world,
  }) => {
    signInAs(world, member);
    await page.goto(spending);
    await expect(page.getByLabel("Inspect Workspace")).toBeVisible();
    await expect(section(page, "Spend by Task")).toBeVisible();
    for (const title of [
      "Current billing period",
      "Monthly Tenant Budget",
      "Workspace sub-limits",
    ])
      await expect(
        page.getByRole("heading", { name: title, exact: true }),
      ).toHaveCount(0);
    await expect(
      page.locator("#main").getByRole("button", { name: /^(Update|Save)/ }),
    ).toHaveCount(0);
  });
});

test.describe("one person with one Workspace", () => {
  test.use({ start: "personal" });

  test("has one Budget and no words about Tenants", async ({ page, world }) => {
    await page.goto(`/t/${personalTenant}/spending`);
    await expect(
      page.getByRole("heading", {
        name: "Monthly spending limit",
        exact: true,
      }),
    ).toBeVisible();
    await expect(page.locator("#main")).not.toContainText(/Tenant/);
    await expect(
      page.getByRole("heading", { name: "Workspace sub-limits" }),
    ).toHaveCount(0);
    await page.getByLabel("Monthly credits").fill("5");
    await page.getByRole("button", { name: "Update Budget" }).click();
    await expect(section(page, "Current billing period")).toContainText(
      /Budget cap\s*5.00 credits/,
    );
    expect(sentTo(world, "PATCH /api/tenants/:tenant")).toEqual([
      { monthly_budget_nanocredits: 5_000_000_000 },
    ]);
  });
});
