import { expect, test } from "@playwright/test";
import { setup } from "./collaboration-fixture";

test("request progress keeps transactions available when ordinary data is blocked", async ({
  page,
}) => {
  await setup(page, { subject: true });
  await page.route("**/api/state**", (route) =>
    route.fulfill({ status: 503, json: { error: "visibility pending" } }),
  );
  await page.route("**/api/transactions", (route) =>
    route.fulfill({ json: [] }),
  );
  await page.goto("/settings?view=transactions&channel=thread-one");
  await expect(page).toHaveURL(
    /\/collaboration\?channel=thread-one&view=progress$/,
  );
  await expect(
    page
      .getByRole("dialog")
      .getByRole("heading", { name: "Transactions", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("dialog").getByRole("alert")).toContainText(
    "visibility pending",
  );
  await expect(
    page.getByRole("heading", { name: "Peer transaction trust", exact: true }),
  ).toHaveCount(0);
  await page.keyboard.press("Escape");
  await page
    .getByRole("button", { name: "Consistency and recovery", exact: true })
    .click();
  await expect(
    page
      .getByRole("dialog")
      .getByRole("heading", { name: "Transactions", exact: true }),
  ).toBeVisible();
});
