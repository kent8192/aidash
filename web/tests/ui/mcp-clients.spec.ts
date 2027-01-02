/** MCP clients: Account Menu session management, Shared Tenant switch, and provenance badges. */
import { busyTask } from "../busy-task.ts";
import {
  administrator,
  consent,
  mcpClient,
  member,
  message,
  minutes,
  owner,
  personalTenant,
  sharedId,
  sharedTenant,
  taskId,
  tenant,
  uuid,
} from "../workspace-data.ts";
import { expect, sentTo, test } from "../workspace-fixture.ts";
import { newRegistry, signInAs } from "../workspace-server.ts";

const home = `/w/${sharedId}/tasks`;
const taskAddress = `/w/${sharedId}/tasks/${taskId}`;
const sharedSettings = `/t/${sharedTenant}/settings`;
const personalSettings = `/t/${personalTenant}/settings`;

test.describe("Account Menu MCP clients", () => {
  test("hides the MCP clients group when empty or when OAuth is unavailable (404)", async ({
    page,
    world,
  }) => {
    await page.goto(home);
    await page.getByRole("button", { name: "Account" }).click();
    await expect(page.getByTestId("mcp-clients")).toHaveCount(0);

    world.mcpClientsUnavailable = true;
    await page.reload();
    await page.getByRole("button", { name: "Account" }).click();
    await expect(page.getByTestId("mcp-clients")).toHaveCount(0);
  });

  test("toggles visible Tenants, prevents unchecking the last one, respects admin disable, shows errors, and revokes", async ({
    page,
    world,
  }) => {
    // Another Tenant that Aki does NOT belong to must never appear.
    const outsiders = tenant({
      id: uuid(88),
      slug: "outsiders",
      label: "Outsiders Corp",
      owner_identity_id: member,
    });
    world.tenants.push(outsiders);
    world.registries[outsiders.id] = newRegistry([]);

    const claude = mcpClient({
      id: uuid(1501),
      client_name: "Claude Code",
      client_id: "https://claude.example.test/oauth/client.json",
      selected_tenant_ids: [personalTenant],
      last_used_at: minutes(-5),
    });
    const codex = mcpClient({
      id: uuid(1502),
      client_name: "Codex CLI",
      client_id: "https://codex.example.test/oauth/client.json",
      selected_tenant_ids: [personalTenant, sharedTenant],
      last_used_at: null,
    });
    world.mcpClients.push(claude, codex);

    await page.goto(home);
    await page.getByRole("button", { name: "Account" }).click();
    const group = page.getByTestId("mcp-clients");
    await expect(group).toBeVisible();
    await expect(group).not.toContainText("Outsiders Corp");

    const claudeCard = group.getByRole("article", { name: "Claude Code" });
    await expect(claudeCard).toContainText(claude.client_id);
    await expect(claudeCard).toContainText("Last used");
    const akiBox = claudeCard.getByLabel("Aki");
    const labBox = claudeCard.getByLabel("Kestrel Lab");
    await expect(akiBox).toBeChecked();
    await expect(akiBox).toBeDisabled();
    await expect(labBox).not.toBeChecked();
    await expect(labBox).toBeEnabled();

    // Check Kestrel Lab -> PATCH with both Tenants; now Aki can be unchecked.
    await labBox.check();
    await expect(labBox).toBeChecked();
    await expect(akiBox).toBeEnabled();
    expect(sentTo(world, "PATCH /api/mcp-clients/:client")).toEqual([
      { selected_tenant_ids: [personalTenant, sharedTenant] },
    ]);

    // Uncheck Aki -> PATCH with only Kestrel Lab; now Kestrel Lab is last selected.
    await akiBox.uncheck();
    await expect(akiBox).not.toBeChecked();
    await expect(labBox).toBeDisabled();
    expect(sentTo(world, "PATCH /api/mcp-clients/:client").at(-1)).toEqual({
      selected_tenant_ids: [sharedTenant],
    });

    // Mutation errors render cleanly inside the client card and revert the checkbox.
    world.failing.add("PATCH /api/mcp-clients/:client");
    await akiBox.click();
    await expect(claudeCard.getByRole("alert")).toBeVisible();
    await expect(akiBox).not.toBeChecked();
    world.failing.delete("PATCH /api/mcp-clients/:client");

    // Codex card shows Authorized timestamp when never used, and Revoke removes it.
    const codexCard = group.getByRole("article", { name: "Codex CLI" });
    await expect(codexCard).toContainText("Authorized");
    await codexCard.getByRole("button", { name: "Revoke" }).click();
    await expect(codexCard).toHaveCount(0);
    expect(sentTo(world, "DELETE /api/mcp-clients/:client")).toHaveLength(1);

    // Revoking the last client hides the entire group.
    await claudeCard.getByRole("button", { name: "Revoke" }).click();
    await expect(group).toHaveCount(0);
  });
});

test.describe("Shared Tenant MCP clients switch", () => {
  test("Owner and Administrator can disable and re-enable MCP clients, disabling selection in Account Menu", async ({
    page,
    world,
  }) => {
    world.mcpClients.push(
      mcpClient({
        id: uuid(1503),
        client_name: "Claude Code",
        selected_tenant_ids: [personalTenant],
      }),
    );

    // Not shown on Personal Tenant settings.
    await page.goto(personalSettings);
    await expect(
      page.getByRole("heading", { name: "MCP clients" }),
    ).toHaveCount(0);

    // Shown on Shared Tenant settings for Owner.
    await page.goto(sharedSettings);
    const toggle = page.getByLabel(
      "Allow external MCP clients for this Shared Tenant",
    );
    await expect(toggle).toBeChecked();
    await toggle.uncheck();
    await expect(toggle).not.toBeChecked();
    expect(sentTo(world, "PATCH /api/tenants/:tenant")).toEqual([
      { mcp_clients_enabled: false },
    ]);

    // Persists across reload and marks the Tenant disabled by administrator in Account Menu.
    await page.reload();
    await expect(toggle).not.toBeChecked();
    await page.getByRole("button", { name: "Account" }).click();
    const card = page
      .getByTestId("mcp-clients")
      .getByRole("article", { name: "Claude Code" });
    const disabledLab = card.getByLabel(
      /Kestrel Lab.*Disabled by administrator/,
    );
    await expect(disabledLab).toBeDisabled();
    await page.keyboard.press("Escape");

    // Administrator can re-enable it.
    signInAs(world, administrator);
    await page.goto(sharedSettings);
    await expect(toggle).not.toBeChecked();
    await toggle.check();
    await expect(toggle).toBeChecked();
    expect(sentTo(world, "PATCH /api/tenants/:tenant").at(-1)).toEqual({
      mcp_clients_enabled: true,
    });

    // Member cannot see the switch.
    signInAs(world, member);
    await page.goto(sharedSettings);
    await expect(
      page.getByRole("heading", { name: "MCP clients" }),
    ).toHaveCount(0);
  });
});

test.describe("MCP client provenance display", () => {
  for (const [locale, expected] of [
    [
      "en-US",
      {
        viaClaude: "via Claude Code",
        viaCodex: "via Codex",
        humanDialog: "Answered in client dialog",
        modelTool: "Answered by client model",
        decider: "You",
        filterView: "Filter view",
        board: /^Board/,
        activity: "Activity",
        show: "Show",
        runs: /^Runs/,
        history: "External call history (2)",
      },
    ],
    [
      "ja-JP",
      {
        viaClaude: "Claude Code 経由",
        viaCodex: "Codex 経由",
        humanDialog: "クライアントのダイアログで回答",
        modelTool: "クライアントのAIがツールで回答",
        decider: "自分",
        filterView: "表示切替",
        board: /^ボード/,
        activity: "アクティビティ",
        show: "表示",
        runs: /^Run/,
        history: "外部操作の履歴（2）",
      },
    ],
  ] as const) {
    test(`renders Task, Message/Board, and Consent provenance in ${locale}`, async ({
      page,
      world,
    }) => {
      const shelf = busyTask(world);
      shelf.tasks[0].mcp_client = {
        client_id: "https://claude.example.test/client.json",
        client_name: "Claude Code",
      };
      shelf.messages.push(
        message({
          id: uuid(190),
          from: owner,
          board_kind: "announcement",
          body: "Use the peer-reviewed appendix.",
          mcp_client: {
            client_id: "https://claude.example.test/client.json",
            client_name: "Claude Code",
            answer_source: "human_dialog",
          },
          created_at: minutes(-3),
        }),
        message({
          id: uuid(191),
          from: owner,
          board_kind: "finding",
          body: "Confirmed table 2 totals match.",
          mcp_client: {
            client_id: "https://codex.example.test/client.json",
            client_name: "Codex",
            answer_source: "model_tool",
          },
          created_at: minutes(-2),
        }),
      );
      shelf.approvals.push(
        consent({
          id: uuid(720),
          operation_id: uuid(730),
          status: "approved",
          decided_by: owner,
          decided_at: minutes(-4),
          mcp_client: {
            client_id: "https://claude.example.test/client.json",
            client_name: "Claude Code",
            answer_source: "human_dialog",
          },
          created_at: minutes(-6),
        }),
        consent({
          id: uuid(721),
          operation_id: uuid(731),
          status: "denied",
          decided_by: owner,
          decided_at: minutes(-3),
          mcp_client: {
            client_id: "https://codex.example.test/client.json",
            client_name: "Codex",
            answer_source: "model_tool",
          },
          created_at: minutes(-5),
        }),
      );

      await page.addInitScript(
        (lang) => localStorage.setItem("aidash-locale", lang),
        locale,
      );

      // Tasks list row shows Task provenance.
      await page.goto(home);
      await expect(
        page
          .locator("#main")
          .getByRole("link", { name: /Compare three papers/ }),
      ).toContainText(expected.viaClaude);

      // Task header, Inspector Goal, and Conversation messages show provenance.
      await page.goto(taskAddress);
      await expect(page.locator("#main header").first()).toContainText(
        expected.viaClaude,
      );
      await expect(page.locator("aside")).toContainText(expected.viaClaude);

      const log = page.getByRole("log");
      const dialogMsg = log
        .getByRole("article")
        .filter({ hasText: "Use the peer-reviewed appendix." });
      await expect(dialogMsg).toContainText(expected.viaClaude);
      await expect(dialogMsg).toContainText(expected.humanDialog);

      const modelMsg = log
        .getByRole("article")
        .filter({ hasText: "Confirmed table 2 totals match." });
      await expect(modelMsg).toContainText(expected.viaCodex);
      await expect(modelMsg).toContainText(expected.modelTool);

      // Board view also renders provenance for both entries.
      await page
        .getByRole("group", { name: expected.filterView })
        .getByRole("button", { name: expected.board })
        .click();
      await expect(
        log
          .getByRole("article")
          .filter({ hasText: "Use the peer-reviewed appendix." }),
      ).toContainText(expected.humanDialog);
      await expect(
        log
          .getByRole("article")
          .filter({ hasText: "Confirmed table 2 totals match." }),
      ).toContainText(expected.modelTool);

      // Consent history shows via <client_name>, answer_source, decided_by, decided_at.
      await page.goto(`${taskAddress}?view=activity`);
      await page
        .getByRole("group", { name: expected.show })
        .getByRole("button", { name: expected.runs })
        .click();
      await page.getByText(expected.history).click();
      const history = page
        .locator("details")
        .filter({ hasText: expected.history });
      await expect(history).toContainText(expected.viaClaude);
      await expect(history).toContainText(expected.humanDialog);
      await expect(history).toContainText(expected.viaCodex);
      await expect(history).toContainText(expected.modelTool);

      // Expand the first consent row and check CallFacts displays decider + provenance.
      await history.locator("details summary").first().click();
      await expect(history.locator("dl").first()).toContainText(
        expected.decider,
      );
      await expect(history.locator("dl").first()).toContainText(
        expected.viaCodex,
      );
      await expect(history.locator("dl").first()).toContainText(
        expected.modelTool,
      );
    });
  }
});
