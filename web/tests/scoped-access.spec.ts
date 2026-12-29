import { test, expect } from "@playwright/test";
import {
  createTenant,
  defaultNode,
  issueSubjectCredential,
} from "./tenant-fixture";
import {
  deploymentAdministratorToken,
  installBearerDashboard,
  selectDashboardLanguage,
} from "./auth-fixture";
import { createServer } from "node:http";
import { KeylessFixture, serveKeyless } from "./keyless-ports";
import { randomUUID } from "node:crypto";

test("subject dashboard completes a conversation and clears expired access", async ({
  page,
  request,
}) => {
  // The dashboard session's credential expires on its own (below), so the
  // test waits for that after its last step.
  test.setTimeout(150000);
  const call = (name: string, args: Record<string, string>) => ({
    role: "assistant",
    content: null,
    tool_calls: [
      {
        id: name,
        type: "function",
        function: { name, arguments: JSON.stringify(args) },
      },
    ],
  });
  const responses = [
    call("human_request", { kind: "QUESTION", prompt: "Scoped confirmation" }),
    call("goal_propose", { goal: "Deliver the confirmed answer." }),
    { role: "assistant", content: "Scoped task completed" },
    {
      role: "assistant",
      content: JSON.stringify({
        verdict: "met",
        reason: "The confirmed answer was delivered.",
      }),
    },
  ];
  const provider = createServer(async (req, res) => {
    for await (const chunk of req) void chunk;
    const message = responses.shift();
    if (!message) {
      res.writeHead(500);
      res.end("Unexpected model call");
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        choices: [
          {
            index: 0,
            finish_reason: "tool_calls" in message ? "tool_calls" : "stop",
            message,
          },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      }),
    );
  });
  const providerOrigin = await serveKeyless(
    provider,
    KeylessFixture.scopedAccess,
  );
  try {
    const api = async (
      path: string,
      body?: unknown,
      token = deploymentAdministratorToken(),
    ) => {
      const options = { headers: { authorization: `Bearer ${token}` } };
      const response =
        body === undefined
          ? await request.get(path, options)
          : await request.post(path, { ...options, data: body });
      expect(response.status(), await response.text()).toBe(200);
      return response.json();
    };
    const id = `scoped-${randomUUID()}`;
    const tenant = await createTenant(
      request,
      deploymentAdministratorToken(),
      `tenant-${id}`,
    );
    const initial = await api(`/api/authorization/${tenant}`);
    const policy = (
      subjects: Record<string, { kind: string; node?: string }>,
      revision: number,
    ) => ({
      expected_revision: revision,
      bundle: {
        ...initial.bundle,
        subjects: { ...initial.bundle.subjects, ...subjects },
        policies: [
          {
            id: "approved-work",
            effect: "allow",
            subjects: { any: true },
            actions: ["*"],
            resources: { kinds: ["*"] },
          },
        ],
      },
    });
    // A Deployment Administrator holds no Tenant authority (#484): the host
    // issues the credential, which then reads the Tenant's default Node, and
    // the Agent subject joins the policy in a second replacement.
    await api(
      `/api/authorization/${tenant}`,
      policy({ alice: { kind: "user" } }, 1),
    );
    const credential = issueSubjectCredential(tenant, "alice");
    const node = await defaultNode(request, credential.token, tenant);
    await api(
      `/api/authorization/${tenant}`,
      policy(
        {
          alice: { kind: "user" },
          [`${node.address}/agents/${id}@1.0.0`]: {
            kind: "agent",
            node: node.name,
          },
        },
        2,
      ),
    );
    for (const [kind, entryId, config] of [
      [
        "model",
        `${id}-model`,
        {
          provider: "openai_compatible",
          model_id: "fixture",
          endpoint: `${providerOrigin}/v1`,
          context_window: 128000,
          provider_max_output_tokens: 4096,
          modalities: ["text"],
          cost: {},
        },
      ],
      [
        "agent",
        id,
        {
          model: { id: `${id}-model`, version: "1.0.0" },
          instructions: "Ask the human once, then complete the task.",
          bindings: [],
          remove_default: ["file_search", "file_read"],
        },
      ],
    ] as const) {
      await api(
        "/api/registry",
        {
          kind,
          id: entryId,
          version: "1.0.0",
          name: { en: entryId },
          description: { en: "Scoped browser fixture" },
          schema: { type: "object" },
          config,
        },
        credential.token,
      );
    }
    for (const entryId of [`${id}-model`, id]) {
      await api(
        `/api/authorization/${tenant}/catalog`,
        {
          entry: { id: entryId, version: "1.0.0" },
          expected_revision: 0,
          enabled: true,
          node: node.name,
        },
        credential.token,
      );
    }
    const administrativeRequests: string[] = [];
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    page.on("request", (req) => {
      if (/\/api\/marketplace(?:\?|$)/.test(req.url()))
        administrativeRequests.push(req.url());
    });
    // A Deployment Administrator holds no Tenant authority (#484) and a
    // Subject Credential cannot revoke itself, so the dashboard session runs on
    // a short-lived credential that simply expires; the client reports an
    // expired and a revoked credential the same way.
    const session = issueSubjectCredential(tenant, "alice", 75);
    await installBearerDashboard(page, session.token, {
      tenant,
      name: "alice",
    });
    await page.goto("/");
    await expect(page.locator("#main")).toBeVisible();
    await page.goto("/settings");
    await expect(
      page.locator('.collab-settings-select option[value="marketplace"]'),
    ).toHaveCount(0);
    await expect(
      page.locator('.collab-settings-select option[value="authorization"]'),
    ).toHaveCount(0);
    await page.goto("/collaboration");
    await page.getByRole("button", { name: "新しい依頼", exact: true }).click();
    const dialog = page.getByRole("dialog");
    // The request becomes the description of the Thread's Root Task (#1008).
    await dialog
      .getByLabel("依頼", { exact: true })
      .fill(id + "\nComplete a tenant conversation");
    await dialog.getByText("コンダクターのモデル（任意）").click();
    await dialog
      .getByRole("combobox", { name: "プロバイダーのモデルID" })
      .fill(`${id}-model`);
    await dialog
      .getByRole("option", { name: new RegExp(id + "-model") })
      .click();
    const opening = page.waitForResponse(
      (response) =>
        new URL(response.url()).pathname === "/api/threads" &&
        response.request().method() === "POST",
    );
    await dialog.getByRole("button", { name: "依頼する", exact: true }).click();
    const opened = await opening;
    // The dashboard navigates to the new Thread after the response.
    expect(opened.status(), "Open the Thread").toBe(200);
    await expect(dialog).toHaveCount(0);
    await page
      .locator(".request-card")
      .filter({ hasText: "Scoped confirmation" })
      .click({ timeout: 30000 });
    await dialog.getByLabel("回答", { exact: true }).fill("Confirmed");
    await dialog.getByRole("button", { name: "送信", exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await page.getByRole("button", { name: "判断待ち 1", exact: true }).click();
    const goalApproval = page
      .getByRole("region", { name: "あなたの承認待ち" })
      .getByRole("article", { name: "ツール呼び出しの承認" })
      .filter({ hasText: "Deliver the confirmed answer." });
    const decision = page.waitForResponse(
      (response) =>
        response.request().method() === "POST" &&
        /^\/api\/capabilities\/approvals\/[^/]+\/decide$/.test(
          new URL(response.url()).pathname,
        ),
    );
    await goalApproval.getByRole("button", { name: "今回だけ許可" }).click();
    const decided = await decision;
    // Completing the approval can navigate away and discard the response body.
    expect(decided.status(), "Approve the proposed Goal").toBe(200);
    await expect
      .poll(
        async () => {
          const response = await request.get("/api/state", {
            headers: { authorization: `Bearer ${credential.token}` },
          });
          const state = await response.json();
          return state.tasks.find(
            (task: { title: string }) => task.title === id,
          )?.status;
        },
        // Worker finalization follows the model response, Goal judgment, and
        // durable recovery; slower polling also avoids lock contention with /api/state.
        { timeout: 60000, intervals: [500, 1000] },
      )
      .toBe("COMPLETED");
    const response = await request.get("/api/state", {
      headers: { authorization: `Bearer ${credential.token}` },
    });
    const scoped = await response.json();
    expect(scoped.access).toEqual({
      kind: "subject",
      tenant,
      subject: "alice",
    });
    expect(
      scoped.threads.find((thread: { title: string }) => thread.title === id)
        ?.created_by,
    ).toBe("alice");
    // /api/state lists only pending Human Requests (#664); answered ones are paged.
    const answeredRequests = await (
      await request.get("/api/human-requests?state=answered", {
        headers: { authorization: `Bearer ${credential.token}` },
      })
    ).json();
    expect(scoped.human_requests).toHaveLength(0);
    expect(answeredRequests.items[0].answered_by).toBe("alice");
    const completedTask = scoped.tasks.find(
      (task: { title: string }) => task.title === id,
    );
    const completionThread = await request.get(
      `/api/threads/${completedTask.thread_id}`,
      { headers: { authorization: `Bearer ${credential.token}` } },
    );
    expect(completionThread.ok()).toBe(true);
    const snapshot = await completionThread.json();
    expect(
      snapshot.messages.filter(
        (message: { completion?: { task_id: string } }) =>
          message.completion?.task_id === completedTask.id,
      ),
    ).toHaveLength(1);
    await page.goto("/settings");
    await expect(page.getByText(tenant, { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Peerを追加" })).toHaveCount(
      0,
    );
    await selectDashboardLanguage(page, "en-US");
    await expect(page.getByText("Signed in as", { exact: true })).toBeVisible();
    await page.screenshot({
      path: "../private/dashboard-scoped-access.png",
      fullPage: true,
    });
    await expect(
      page.getByRole("button", { name: "Sign in with Google" }),
    ).toBeVisible({
      timeout: 90000,
    });
    await expect(page.getByRole("alert")).toContainText("expired or revoked");
    expect(
      await page.evaluate(() => sessionStorage.getItem("aidash-token")),
    ).toBeNull();
    expect(administrativeRequests).toEqual([]);
    expect(errors).toEqual([]);
  } finally {
    provider.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      provider.close((error) => (error ? reject(error) : resolve())),
    );
  }
});
