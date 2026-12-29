// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import type { Page } from "@playwright/test";
import { sharedId } from "../../../web/tests/workspace-data";
import { expect, test } from "./fixtures/hosted";

const home = `/w/${sharedId}/tasks`;
async function openAccount(page: Page) {
  await page.goto(home);
  await page
    .getByRole("button", { name: "Account settings", exact: true })
    .click();
  await expect(
    page.getByRole("button", { name: "Log out on this device" }),
  ).toBeVisible();
}
const setup = (page: Page) =>
  page.getByRole("button", { name: "Set up two-step verification" });

test("account settings starts GCIP enrollment through the session's own sign-in", async ({
  page,
}) => {
  await openAccount(page);
  await page.route("**/auth/login?**", (route) =>
    route.fulfill({ contentType: "text/plain", body: "sign-in fixture" }),
  );
  const login = page.waitForRequest("**/auth/login?**");
  await setup(page).click();
  const url = new URL((await login).url());
  expect([...url.searchParams]).toEqual([["return_to", home]]);
  // The sign-in page reads this intent after the transaction redirect.
  expect(
    await page.evaluate(() => sessionStorage.getItem("aidash.gcip.enroll")),
  ).not.toBeNull();
});

test("the setup entry is offered only to GCIP sessions", async ({
  page,
  hosted,
}) => {
  hosted.provider = "oidc";
  await openAccount(page);
  await expect(setup(page)).toHaveCount(0);
});
