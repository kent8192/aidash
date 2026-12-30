// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { createServer } from "node:http";
import { expect, test } from "@playwright/test";
import { mockGcip } from "./fixtures/gcip";

test("GCIP browser sign-in returns to the desktop consent page and its loopback callback", async ({
  page,
}) => {
  let callback;
  const server = createServer((request, response) => {
    callback ??= request.url;
    response.end("Desktop callback received");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const answer = `http://127.0.0.1:${server.address().port}/callback?code=one-use-code&state=desktop-state`;
    const consent = "/auth/desktop/authorize?request=fixture";
    await mockGcip(page, consent);
    // The server's own page: the person agrees there, not in the dashboard.
    await page.route("**/auth/desktop/authorize**", (route) =>
      route.request().method() === "POST"
        ? route.fulfill({ status: 303, headers: { location: answer } })
        : route.fulfill({
            contentType: "text/html",
            body: `<h1>Sign in to Aidash Desktop</h1><form action="/auth/desktop/authorize" method="post"><input type="hidden" name="request" value="fixture"><button type="submit">Continue to Aidash Desktop</button></form>`,
          }),
    );
    await page.goto(`/sign-in?return_to=${encodeURIComponent(consent)}`);
    await page
      .getByLabel("Email address", { exact: true })
      .fill("person@acme.test");
    const login = page.waitForRequest(
      (request) =>
        new URL(request.url()).pathname === "/auth/login" &&
        request.method() === "POST",
    );
    await page.getByRole("button", { name: "Continue", exact: true }).click();
    expect(
      new URLSearchParams((await login).postData() ?? "").get("return_to"),
    ).toBe(consent);
    await page
      .getByRole("button", { name: "Continue with Google", exact: true })
      .click();
    await expect(page).toHaveURL(
      /\/auth\/desktop\/authorize\?request=fixture$/,
    );
    await page
      .getByRole("button", { name: "Continue to Aidash Desktop" })
      .click();
    await expect(page).toHaveURL(answer);
    expect(callback).toBe("/callback?code=one-use-code&state=desktop-state");
  } finally {
    await new Promise((resolve) => {
      server.close(resolve);
      server.closeAllConnections();
    });
  }
});
