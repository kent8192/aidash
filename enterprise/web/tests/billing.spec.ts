// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import type { Page } from "@playwright/test";
import { selectDashboardLanguage } from "../../../web/tests/auth-fixture";
import {
  member,
  minutes,
  personalId,
  sharedId,
} from "../../../web/tests/workspace-data";
import { expect, test } from "./fixtures/hosted";

const team = { tier: "team", slots: 5, status: "active" } as const;
/** The value beside a label in the Slots section. */
const fact = (page: Page, label: string) =>
  page
    .getByRole("term")
    .filter({ hasText: label })
    .locator("xpath=following-sibling::dd[1]");

test("the Owner lowers the Slots of the subscription and lifts the limit again", async ({
  page,
  hosted,
}) => {
  hosted.accounts[sharedId] = { subscription: team, active_slots: 2 };
  await page.goto(`/w/${sharedId}/usage`);
  await expect(fact(page, "In use")).toHaveText("2 of 5");
  await expect(fact(page, "Set by the Owner")).toHaveText("No limit");
  await expect(fact(page, "Subscription")).toHaveText("team");
  await expect(fact(page, "State")).toHaveText("Active");
  await expect(fact(page, "Slots included")).toHaveText("5");
  const limit = page.getByLabel("Slots to use at most");
  const save = page.getByRole("button", { name: "Save Slots" });
  await limit.fill("3");
  await save.click();
  await expect(fact(page, "In use")).toHaveText("2 of 3");
  await expect(fact(page, "Set by the Owner")).toHaveText("3");
  // The server refuses zero, a part of a Slot and more than it can store.
  for (const wrong of ["0", "1.5", "65536"]) {
    await limit.fill(wrong);
    await save.click();
    await expect(limit).toHaveJSProperty("validity.valid", false);
  }
  await limit.fill("");
  await save.click();
  await expect(fact(page, "In use")).toHaveText("2 of 5");
  expect(hosted.changes).toEqual([{ slot_limit: 3 }, { slot_limit: null }]);
});

test("a Member reads the Slots, which only the Owner limits", async ({
  page,
  world,
  hosted,
}) => {
  world.session = world.people[member];
  hosted.accounts[sharedId] = {
    subscription: team,
    slot_limit: 3,
    active_slots: 1,
  };
  await page.goto(`/w/${sharedId}/usage`);
  await expect(fact(page, "In use")).toHaveText("1 of 3");
  await expect(
    page.getByText("Only the Owner can limit the Slots."),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Save Slots" })).toHaveCount(0);
});

test("without a subscription nothing limits the Slots", async ({ page }) => {
  await page.goto(`/w/${personalId}/usage`);
  await expect(fact(page, "In use")).toHaveText("0, no limit");
  await expect(fact(page, "Subscription")).toHaveCount(0);
});

for (const [name, subscription, said] of [
  [
    "a late payment within the grace period",
    { ...team, status: "past_due", grace_ends_at: minutes(60) },
    /^Payment for this Workspace is overdue\. Its Slots stay available until .+\.$/,
  ],
  [
    "a late payment after the grace period",
    { ...team, status: "past_due", grace_ends_at: minutes(-60) },
    "Payment for this Workspace is overdue and the grace period is over. Runs at work can go on, but no Run starts or resumes.",
  ],
  [
    "a suspended subscription",
    { ...team, status: "suspended" },
    "This Workspace's subscription is suspended. Runs at work can go on, but no Run starts or resumes.",
  ],
  [
    "an ended subscription",
    { ...team, status: "canceled" },
    "This Workspace's subscription has ended. Runs at work can go on, but no Run starts or resumes.",
  ],
] as const)
  test(`every screen of the Workspace says so for ${name}`, async ({
    page,
    hosted,
  }) => {
    hosted.accounts[sharedId] = { subscription };
    const banner = page.getByRole("status").filter({ hasText: said });
    await page.goto(`/w/${sharedId}/tasks`);
    await expect(banner).toBeVisible();
    await page.keyboard.press("3");
    await expect(page.locator("#main h1")).toHaveText("Memory");
    await expect(banner).toBeVisible();
    // Another Workspace has a subscription of its own.
    await page.goto(`/w/${personalId}/tasks`);
    await expect(page.locator("#main h1")).toHaveText("Tasks");
    await expect(banner).toHaveCount(0);
  });

test("the Slots and the banner follow the language", async ({
  page,
  hosted,
}) => {
  hosted.accounts[sharedId] = {
    subscription: { ...team, status: "suspended" },
  };
  await page.goto(`/w/${sharedId}/usage`);
  await selectDashboardLanguage(page, "ja-JP");
  await expect(
    page.getByText(
      "このワークスペースのサブスクリプションは一時停止中です。 作業中の Run は続きますが、Run の開始と再開はできません。",
    ),
  ).toBeVisible();
  await expect(fact(page, "使用中")).toHaveText("0 / 0");
  await expect(fact(page, "状態")).toHaveText("一時停止");
});

test("the rest of the page works while billing cannot be read", async ({
  page,
}) => {
  await page.route("**/api/workspaces/*/billing", (route) =>
    route.fulfill({ status: 503, json: { error: "Billing is unavailable" } }),
  );
  await page.goto(`/w/${sharedId}/usage`);
  const refused = page.getByRole("alert");
  await expect(refused).toHaveText("Billing is unavailable", {
    timeout: 10_000,
  });
  await expect(page.getByRole("button", { name: "Save Budget" })).toBeVisible();
  await page.unroute("**/api/workspaces/*/billing");
});
