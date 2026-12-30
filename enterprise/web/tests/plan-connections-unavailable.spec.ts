// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { personalTenant } from "../../../web/tests/workspace-data";
import { expect, test } from "./fixtures/hosted";

test("hosted bundles omit personal Plan entrypoints and never call Plan endpoints", async ({
  page,
}) => {
  const asked: string[] = [];
  page.on("request", (request) => {
    if (request.url().includes("/plan-connections/")) asked.push(request.url());
  });
  // The one place where a self-hosted build offers the person's own Plan.
  await page.goto(`/t/${personalTenant}/registry?kind=connections`);
  const main = page.locator("#main");
  await expect(
    main.getByRole("heading", { name: "openrouter", exact: true }),
  ).toBeVisible();
  await expect(main.getByText("ChatGPT Plan")).toHaveCount(0);
  await page.goto(`/t/${personalTenant}/registry`);
  await main.getByRole("button", { name: "Add item", exact: true }).click();
  await page.getByRole("button", { name: "Add Model" }).click();
  const payers = page
    .getByRole("dialog", { name: "Add Model" })
    .getByLabel("Billing Connection")
    .getByRole("option");
  await expect(payers.first()).toBeAttached();
  await expect(payers.filter({ hasText: "ChatGPT" })).toHaveCount(0);
  expect(asked).toEqual([]);
});
