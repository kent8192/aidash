import type { Page } from "@playwright/test";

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

export function deploymentAdministratorToken(): string {
  const token = process.env.AIDASH_E2E_DEPLOYMENT_ADMINISTRATOR_TOKEN;
  if (!token)
    throw new Error("AIDASH_E2E_DEPLOYMENT_ADMINISTRATOR_TOKEN is required");
  return token;
}

/** Use bearer credentials while exercising the OIDC dashboard UI. */
export async function installBearerDashboard(
  page: Page,
  token: string,
  subject?: { tenant: string; name: string },
  selectedContext?: string | null,
) {
  let currentToken = token;
  const sessionId = "fixture-browser-session";
  const context =
    selectedContext !== undefined
      ? selectedContext
      : subject
        ? `mapping:${subject.tenant}:fixture-mapping`
        : "deployment_administrator";
  await page.addInitScript(
    ({ sessionId, context }) => {
      sessionStorage.setItem("aidash-session-id", sessionId);
      if (context) sessionStorage.setItem("aidash-context", context);
      else sessionStorage.removeItem("aidash-context");
    },
    { sessionId, context },
  );
  await page.route("**/auth/config", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ enabled: true, login_url: "/auth/login" }),
    }),
  );
  await page.route("**/auth/session", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        id: sessionId,
        deployment_administrator: !subject,
        mappings: subject
          ? [
              {
                id: "fixture-mapping",
                tenant: subject.tenant,
                subject: subject.name,
              },
            ]
          : [],
      }),
    }),
  );
  await page.route("**/auth/registration", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: "null",
    }),
  );
  await page.route("**/auth/activity", (route) =>
    route.fulfill({ status: 204 }),
  );
  await page.route("**/auth/logout**", (route) =>
    route.fulfill({ status: 204 }),
  );
  await page.route("**/api/**", (route) =>
    route.continue({
      headers: {
        ...route.request().headers(),
        authorization: `Bearer ${currentToken}`,
      },
    }),
  );
  // Like /auth/session, this list belongs to the simulated browser session.
  // The bearer credential supplies API authority.
  await page.route("**/api/mcp-clients", (route) =>
    route.fulfill({ json: [] }),
  );
  return {
    setToken(value: string) {
      currentToken = value;
    },
  };
}
