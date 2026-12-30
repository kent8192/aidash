/** What the Tenant, its Workspaces and Tasks spent, down to each call. */
import type { Page } from "@playwright/test";
import {
  attempt,
  member,
  minutes,
  owner,
  personalTenant,
  sharedId,
  sharedTenant,
  spending as spent,
  taskId,
  uuid,
} from "../workspace-data.ts";
import { selectDashboardLanguage } from "../auth-fixture.ts";
import { expect, test } from "../workspace-fixture.ts";
import { restrictedId } from "../furnished-world.ts";
import { signInAs } from "../workspace-server.ts";

const spending = `/t/${sharedTenant}/spending`;
const section = (page: Page, title: string) =>
  page.locator("section", {
    has: page.getByRole("heading", { name: title, exact: true }),
  });

test("the month keeps apart what has a price, a plan covers or nobody knows", async ({
  page,
  world,
}) => {
  const { usage } = world.shelves[sharedId];
  usage.workspace = spent({
    spent_nanocredits: 11_000_000_000,
    included_calls: 4,
    unknown_cost_calls: 2,
  });
  usage.tasks = [
    {
      ...spent({ spent_nanocredits: 1_000_000_000, unknown_cost_calls: 2 }),
      task_id: taskId,
      title: "Compare three papers",
    },
    {
      ...spent({ spent_nanocredits: 0, included_calls: 4 }),
      task_id: uuid(21),
      title: "Check the figures",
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
    attempt({
      attempt_id: uuid(1304),
      payment: "included",
      actual_nanocredits: null,
      created_at: minutes(-20),
    }),
    attempt({
      attempt_id: uuid(1305),
      actual_nanocredits: null,
      input_tokens: null,
      output_tokens: null,
      created_at: minutes(-25),
    }),
  ];
  await page.goto(spending);
  const month = section(page, "Monthly spend: Research");
  for (const fact of [
    /Spent\s*11.00 credits/,
    /Included in plan\s*4 calls/,
    /Unknown\s*2 calls/,
    /Input tokens\s*120,000/,
    /Output tokens\s*8,000/,
  ])
    await expect(month).toContainText(fact);
  const byTask = section(page, "Spend by Task");
  await expect(byTask).toContainText("1.00 credits · Unknown: 2 calls");
  // What a subscription covers did not cost nothing.
  await expect(byTask).toContainText(
    "Check the figuresIncluded in plan: 4 calls",
  );
  // The ledger is folded away. What is still open comes first in it, although
  // it is the oldest.
  const calls = page.locator("#main").getByRole("row");
  await expect(calls).toHaveCount(0);
  await page.getByText("Model dispatch log (6)").click();
  await expect(calls.nth(1)).toContainText(/Goal Judge.*—In flight/);
  await expect(calls.nth(2)).toContainText(
    /Execution.*UnknownOutcome unconfirmed/,
  );
  await expect(calls.nth(3)).toContainText(/Dreaming.*Not dispatched/);
  await expect(calls.nth(4)).toContainText(
    /Execution4,000 \/ 2500\.012Settled/,
  );
  await expect(calls.nth(5)).toContainText(/Included in planSettled/);
  await expect(calls.nth(6)).toContainText(/— \/ —UnknownSettled/);
  await selectDashboardLanguage(page, "ja-JP");
  await expect(calls.nth(5)).toContainText("契約内");
  await expect(calls.nth(6)).toContainText("不明");
});

test.describe("a Tenant with two Workspaces", () => {
  test.use({ start: "furnished" });

  test("adds up what all of them spent, without any limit to set", async ({
    page,
    world,
  }) => {
    Object.assign(world.shelves[restrictedId].usage.workspace, {
      spent_nanocredits: 500_000_000,
      included_calls: 2,
    });
    await page.goto(spending);
    const month = section(page, "Current billing period");
    await expect(month).toContainText(/Spent\s*2.50 credits/);
    await expect(month).toContainText(/Included in plan\s*2 calls/);
    await expect(month).toContainText(/Input tokens\s*240,000/);
    const main = page.locator("#main");
    await expect(main.getByRole("spinbutton")).toHaveCount(0);
    await expect(
      main.getByRole("button", { name: /^(Update|Save)/ }),
    ).toHaveCount(0);
  });

  test("shows the calls of one Workspace at a time, once joined", async ({
    page,
    world,
  }) => {
    await page.goto(`${spending}?workspace=${restrictedId}`);
    // An administrator who has not joined it sees none of its calls.
    await expect(section(page, "Monthly spend: Research")).toBeVisible();
    await expect(page.getByLabel("Inspect Workspace")).toHaveCount(0);
    world.shelves[restrictedId].joined.push(owner);
    await page.reload();
    await expect(section(page, "Monthly spend: Peer review")).toBeVisible();
    await page.getByLabel("Inspect Workspace").selectOption("Research");
    await expect(section(page, "Monthly spend: Research")).toBeVisible();
    await expect(page).toHaveURL(new RegExp(`workspace=${sharedId}`));
  });

  test("shows a Member their Workspaces and not the whole Tenant", async ({
    page,
    world,
  }) => {
    signInAs(world, member);
    await page.goto(spending);
    await expect(page.getByLabel("Inspect Workspace")).toBeVisible();
    await expect(section(page, "Spend by Task")).toBeVisible();
    await expect(section(page, "Current billing period")).toHaveCount(0);
  });
});

test.describe("one person with one Workspace", () => {
  test.use({ start: "personal" });

  test("has one sum and no words about Tenants", async ({ page }) => {
    await page.goto(`/t/${personalTenant}/spending`);
    await expect(section(page, "Current billing period")).toContainText(
      /Spent\s*2.00 credits/,
    );
    await expect(page.locator("#main")).not.toContainText(/Tenant/);
    await expect(page.getByRole("heading", { name: /^Monthly/ })).toHaveCount(
      0,
    );
  });
});
