/** What the dashboard does differently inside the desktop app. */
import type { Page } from "@playwright/test";
import {
  insideDesktop,
  nativeCalls,
  type Native,
} from "../tests/native-side.ts";
import { invitationToken } from "../tests/furnished-world.ts";
import {
  consent,
  minutes,
  personalTenant,
  sharedId,
  uuid,
} from "../tests/workspace-data.ts";
import {
  catchUp,
  expect,
  sentTo,
  test as inBrowser,
} from "../tests/workspace-fixture.ts";

const test = inBrowser.extend<{ native: Native }>({
  native: [
    async ({ page, baseURL }, provide) =>
      provide(await insideDesktop(page, baseURL!)),
    { auto: true },
  ],
});

const account = (page: Page) =>
  page.getByRole("button", { name: "Account" }).click();
const registry = `/t/${personalTenant}/registry?kind=connections`;
const signIn = async (page: Page) => {
  await page.goto(registry);
  await page.getByRole("button", { name: "Claude Code", exact: true }).click();
  await page.getByRole("button", { name: "Sign in to Claude Code" }).click();
};
const callback = "http://localhost:54545/callback?code=one-use&state=fixture";
const posted =
  "POST /api/tenants/:tenant/external-agent-profiles/:harness/callback";

test("an External Agent signs in through the browser and comes back by itself", async ({
  page,
  world,
  native,
}) => {
  native.answers.external_agent_sign_in_wait = () => callback;
  await signIn(page);
  await expect(page.getByText(/^aki@example.test connected/)).toBeVisible();
  expect(nativeCalls(native, "external_agent_sign_in_wait")).toEqual([
    {
      name: "external_agent_sign_in_wait",
      args: {
        id: `${personalTenant}:claude_code`,
        harness: "claude_code",
        authorizationUrl: "https://claude-code.example.test/authorize",
      },
    },
  ]);
  expect(sentTo(world, posted)).toEqual([{ callback_url: callback }]);
});

// Whatever keeps the app from listening, the person can bring the address.
for (const reason of [
  "PORT_IN_USE",
  "Unable to launch the default web browser.",
  "Command external_agent_sign_in_wait not allowed by ACL",
])
  test(`the address is pasted when the app cannot receive it: ${reason}`, async ({
    page,
    world,
    native,
  }) => {
    native.answers.external_agent_sign_in_wait = () => {
      throw new Error(reason);
    };
    await signIn(page);
    // This window opens no other page, so it hands over the address.
    await expect(
      page.getByRole("textbox", { name: "Open this URL in your web browser" }),
    ).toHaveValue("https://claude-code.example.test/authorize");
    await page.getByLabel("Redirect callback URL").fill(callback);
    await page.getByRole("button", { name: "Complete sign-in" }).click();
    await expect(page.getByText(/^aki@example.test connected/)).toBeVisible();
    expect(sentTo(world, posted)).toEqual([{ callback_url: callback }]);
  });

test.describe("with something that waits", () => {
  test.use({ start: "furnished" });

  test("the system says what is new, and the icon how much waits", async ({
    page,
    world,
    native,
  }) => {
    await page.goto("/inbox");
    // What was there before the app started is a number, not news.
    await expect
      .poll(() => nativeCalls(native, "show_waiting").at(-1)?.args)
      .toEqual({ count: 4, notice: null });
    world.shelves[sharedId].approvals.push(
      consent({ id: uuid(70_001), created_at: minutes(1) }),
    );
    await catchUp(page);
    await expect
      .poll(() => nativeCalls(native, "show_waiting").at(-1)?.args)
      .toEqual({
        count: 5,
        notice: {
          title: "External call approval",
          body: "Compare three papers",
        },
      });
    const told = nativeCalls(native, "show_waiting").length;
    await catchUp(page);
    // The same thing is announced once.
    expect(
      nativeCalls(native, "show_waiting")
        .slice(told)
        .filter(({ args }) => args.notice !== null),
    ).toEqual([]);
  });

  test("a refused notification disturbs nothing", async ({ page, native }) => {
    native.answers.show_waiting = () => {
      throw new Error("Unable to display OS notification.");
    };
    await page.goto("/inbox");
    await expect(page.locator("#main").getByRole("link")).toHaveCount(4);
    await expect(page.getByRole("alert")).toHaveCount(0);
  });
});

test("servers live in the account menu, and looking at them changes none", async ({
  page,
  native,
}) => {
  native.settings.profiles.push({
    id: "work",
    name: "Work",
    origin: "https://aidash.work.example.test",
  });
  await page.goto(`/w/${sharedId}/tasks`);
  await account(page);
  await expect(
    page.getByRole("button", { name: "Connect to Work" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Manage servers…" }).click();
  const servers = page.getByRole("dialog", { name: "Servers" });
  await expect(servers).toContainText("Connected");
  await servers.getByRole("button", { name: "Close" }).click();
  expect(nativeCalls(native, "select_connection")).toEqual([]);

  native.answers.save_connection = () => {
    throw new Error("Enter a valid Aidash server URL.");
  };
  await page.evaluate(() => (localStorage["aidash-locale"] = "ja-JP"));
  await page.reload();
  await page.getByRole("button", { name: "アカウント" }).click();
  await page.getByRole("button", { name: "サーバーを管理…" }).click();
  await page.getByLabel("表示名", { exact: true }).fill("Lab");
  await page.getByRole("button", { name: "保存して接続" }).click();
  await expect(page.getByRole("dialog").getByRole("alert")).toHaveText(
    "有効な Aidash サーバーのオリジン URL を入力してください。",
  );
});

test("the first start asks for a server", async ({ page, native, baseURL }) => {
  native.settings = { profiles: [], selected: null };
  await page.goto("/");
  await expect(
    page.getByRole("heading", { name: "Connect to an Aidash server" }),
  ).toBeVisible();
  await page.getByLabel("Label", { exact: true }).fill("Lab");
  await page.getByLabel("Server URL").fill(baseURL!);
  await page.getByRole("button", { name: "Save & connect" }).click();
  await expect(page).toHaveURL(/\/w\/[^/]+\/tasks$/);
  expect(native.settings.selected).toBe("server-0");
});

test.describe("with an invitation", () => {
  test.use({ start: "furnished" });

  test("a pasted invitation opens in the app", async ({ page, baseURL }) => {
    await page.goto(`/w/${sharedId}/tasks`);
    await account(page);
    await page
      .getByRole("button", { name: "Join via invitation link" })
      .click();
    const field = page.getByRole("textbox", { name: "Invitation URL" });
    await field.fill("https://elsewhere.example.test/invitations/abc");
    await expect(page.getByRole("dialog").getByRole("status")).toContainText(
      "https://elsewhere.example.test",
    );
    await field.fill(`${baseURL}/invitations/${invitationToken}`);
    await page.getByRole("button", { name: "Continue to invitation" }).click();
    await expect(page).toHaveURL(`/invitations/${invitationToken}`);
    await expect(
      page.getByRole("button", { name: "Accept & join" }),
    ).toBeVisible();
  });
});
