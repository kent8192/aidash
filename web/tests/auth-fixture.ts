import type { Page } from "@playwright/test";

/** Switches the language the way a person does, in the account menu. */
export async function selectDashboardLanguage(
  page: Page,
  locale: "ja-JP" | "en-US",
) {
  await page
    .getByRole("button", { name: /^(Account settings|アカウント設定)$/ })
    .click();
  await page.getByTestId("language-selector").selectOption(locale);
  await page.keyboard.press("Escape");
}

/**
 * Shows the dashboard of a real server to the person whom `token` belongs to,
 * without an identity provider and a browser session.
 */
export async function installBearerDashboard(
  page: Page,
  token: string,
): Promise<void> {
  await page.route("**/api/**", (route) =>
    route.continue({
      headers: {
        ...route.request().headers(),
        authorization: `Bearer ${token}`,
      },
    }),
  );
}
