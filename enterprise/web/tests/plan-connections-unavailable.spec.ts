// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { connection, personalId } from "../../../web/tests/workspace-data";
import { expect, test } from "./fixtures/hosted";

test("hosted bundles omit personal Plan entrypoints and never call Plan endpoints", async ({
  page,
}) => {
  const asked: string[] = [];
  page.on("request", (request) => {
    if (request.url().includes("/plan-connections/")) asked.push(request.url());
  });
  // The one place where a self-hosted build offers the person's own Plan.
  await page.goto(`/w/${personalId}/connections`);
  const main = page.locator("#main");
  await expect(main.getByText(connection().name).first()).toBeVisible();
  await expect(main.getByText("ChatGPT")).toHaveCount(0);
  await page.getByRole("button", { name: "Add a model" }).click();
  const payers = page
    .getByRole("dialog")
    .getByLabel("Paid through")
    .getByRole("option");
  await expect(payers).toHaveText(["Choose…", connection().name]);
  expect(asked).toEqual([]);
});
