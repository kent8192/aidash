// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { sharedId } from "../../../web/tests/workspace-data";
import { expect, test } from "./fixtures/hosted";

const memory = `/w/${sharedId}/library?kind=memory`;

test("a signed-out person goes to the GCIP page and keeps their place", async ({
  page,
  world,
}) => {
  world.session = null;
  await page.goto(memory);
  await page.getByRole("button", { name: "Sign in", exact: true }).click();
  await expect(page.getByLabel("Email address", { exact: true })).toBeVisible();
  expect(new URL(page.url()).pathname).toBe("/sign-in");
  await expect(page.locator('input[name="return_to"]')).toHaveValue(memory);
  // GCIP has no OIDC redirect to start.
  expect(world.requests).toEqual([]);
});

test.describe("an OIDC provider", () => {
  test.use({ leavesFor: "id.example.test" });

  test("a hosted build in front of it starts its redirect", async ({
    page,
    world,
    hosted,
  }) => {
    world.session = null;
    hosted.provider = "oidc";
    await page.route("https://id.example.test/**", (route) =>
      route.fulfill({ contentType: "text/html", body: "<h1>Provider</h1>" }),
    );
    await page.goto(memory);
    await page.getByRole("button", { name: "Sign in", exact: true }).click();
    await expect(page.getByRole("heading", { name: "Provider" })).toBeVisible();
    expect(world.requests).toEqual([
      { route: "POST /auth/oidc/start", body: { return_to: memory } },
    ]);
  });
});

test("nobody can sign in the wrong way while the provider is unknown", async ({
  page,
  world,
}) => {
  world.session = null;
  await page.route("**/auth/config", (route) =>
    route.fulfill({ status: 503, body: "" }),
  );
  await page.goto(memory);
  await expect(page.getByRole("alert")).toContainText(
    "Unable to reach the Aidash server.",
    { timeout: 10_000 },
  );
  await expect(page.getByRole("button", { name: "Sign in" })).toHaveCount(0);
  await page.unroute("**/auth/config");
});
