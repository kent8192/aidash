// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import type { Page } from "@playwright/test";
import { selectDashboardLanguage } from "../../../web/tests/auth-fixture";
import {
  member,
  personalId,
  personalTenant,
  sharedId,
  sharedTenant,
} from "../../../web/tests/workspace-data";
import { signInAs } from "../../../web/tests/workspace-server";
import { expect, portal, test } from "./fixtures/hosted";

const spending = `/t/${sharedTenant}/spending`;
/** The value beside a label in the section on the plan. */
const fact = (page: Page, label: string) =>
  page
    .locator("section", {
      has: page.getByRole("heading", {
        name: /^(Subscription plan|ご契約プラン)$/,
      }),
    })
    .getByRole("term")
    .filter({ hasText: label })
    .locator("xpath=following-sibling::dd[1]");

test("Spending tells the plan of the Tenant and where it is paid", async ({
  page,
}) => {
  await page.goto(spending);
  await expect(fact(page, "Current plan")).toHaveText("Team");
  await expect(fact(page, "Status")).toHaveText("Active");
  await expect(fact(page, "Concurrent Slots")).toHaveText("5");
  const link = page.getByRole("link", { name: "Manage billing & plan" });
  await expect(link).toHaveAttribute("href", portal);
  await expect(link).toHaveAttribute("rel", /noopener/);
});

const stopped = "Active Runs may finish, but no new Runs can start or resume.";
for (const [status, said] of [
  [
    "past_due",
    "Tenant payment is past due. New Runs cannot start or resume until payment is settled.",
  ],
  ["suspended", `Tenant subscription is suspended. ${stopped}`],
  ["canceled", `Tenant subscription has been canceled. ${stopped}`],
])
  test(`every screen of a Tenant that is ${status} says so, with the way out`, async ({
    page,
    hosted,
  }) => {
    hosted.subscribe(sharedTenant, { status });
    const banner = page.getByRole("status").filter({ hasText: said });
    await page.goto(`/w/${sharedId}/tasks`);
    await expect(banner).toBeVisible();
    await expect(
      banner.getByRole("link", { name: "Update billing method" }),
    ).toHaveAttribute("href", portal);
    for (const place of ["registry", "spending", "settings"]) {
      await page.goto(`/t/${sharedTenant}/${place}`);
      await expect(page.locator("#main h1")).toBeVisible();
      await expect(banner).toBeVisible();
    }
    // Another Tenant has a subscription of its own.
    await page.goto(`/w/${personalId}/tasks`);
    await expect(page.locator("#main h1")).toHaveText("Tasks");
    await expect(banner).toHaveCount(0);
  });

test("someone who cannot pay learns who can", async ({
  page,
  world,
  hosted,
}) => {
  signInAs(world, member);
  hosted.subscribe(sharedTenant, { status: "suspended", portal_url: null });
  await page.goto(`/w/${sharedId}/tasks`);
  const banner = page.getByRole("status").filter({ hasText: "suspended" });
  await expect(banner).toContainText(
    "Contact Aki to update the billing method.",
  );
  await expect(banner.getByRole("link")).toHaveCount(0);
});

test("the plan and the banner follow the language", async ({
  page,
  hosted,
}) => {
  hosted.subscribe(sharedTenant, { status: "suspended" });
  await page.goto(spending);
  await selectDashboardLanguage(page, "ja-JP");
  await expect(
    page.getByText(
      "このテナントのサブスクリプションは停止中です。実行中の Run は継続できますが、新規の開始・再開はできません。",
    ),
  ).toBeVisible();
  await expect(
    page.getByRole("link", { name: "お支払い方法を更新" }),
  ).toBeVisible();
  await expect(fact(page, "ステータス")).toHaveText("停止中");
});

test("the rest of the screen works while billing cannot be read", async ({
  page,
  world,
}) => {
  world.failing.add("GET /api/tenants/:tenant/billing");
  await page.goto(`/t/${personalTenant}/spending`);
  await expect(page.locator("#main").getByRole("alert")).toBeVisible({
    timeout: 10_000,
  });
  await expect(
    page.getByRole("heading", { name: "Spend by Task", exact: true }),
  ).toBeVisible();
});
