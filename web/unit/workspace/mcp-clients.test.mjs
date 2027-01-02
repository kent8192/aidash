import assert from "node:assert/strict";
import { test } from "node:test";
import {
  answerSourceTone,
  describeProvenance,
} from "../../src/mcp/provenance-model.ts";
import {
  clientTenantState,
  isTenantMcpDisabled,
  toggleClientTenant,
  visibleSelectedTenantIds,
} from "../../src/shell/mcp-clients-model.ts";
import {
  personalTenant,
  sharedTenant,
  tenantAs,
  uuid,
} from "../../tests/workspace-data.ts";

const personal = tenantAs("owner", {
  id: personalTenant,
  kind: "personal",
  label: "Aki",
  mcp_clients_enabled: true,
});
const sharedEnabled = tenantAs("owner", {
  id: sharedTenant,
  kind: "shared",
  label: "Kestrel Lab",
  mcp_clients_enabled: true,
});
const sharedDisabled = tenantAs("member", {
  id: uuid(99),
  kind: "shared",
  label: "Locked Org",
  mcp_clients_enabled: false,
});

test("only Shared Tenants with mcp_clients_enabled === false are disabled", () => {
  assert.equal(isTenantMcpDisabled(personal), false);
  assert.equal(
    isTenantMcpDisabled({ kind: "personal", mcp_clients_enabled: false }),
    false,
  );
  assert.equal(isTenantMcpDisabled(sharedEnabled), false);
  assert.equal(
    isTenantMcpDisabled({ kind: "shared", mcp_clients_enabled: undefined }),
    false,
  );
  assert.equal(isTenantMcpDisabled(sharedDisabled), true);
});

test("GitHub-style Tenant toggles enforce at-least-one selected and admin switch", () => {
  const visible = [personal, sharedEnabled, sharedDisabled];

  // Only Personal is selected: cannot uncheck the last selected Tenant.
  assert.deepEqual(clientTenantState([personal.id], visible, personal.id), {
    checked: true,
    disabled: true,
    reason: "last_selected",
  });
  assert.equal(toggleClientTenant([personal.id], visible, personal.id), null);

  // Can add an enabled Shared Tenant.
  assert.deepEqual(
    clientTenantState([personal.id], visible, sharedEnabled.id),
    {
      checked: false,
      disabled: false,
      reason: null,
    },
  );
  assert.deepEqual(
    toggleClientTenant([personal.id], visible, sharedEnabled.id),
    [personal.id, sharedEnabled.id],
  );

  // With two Tenants selected, either enabled Tenant can be unchecked.
  const both = [personal.id, sharedEnabled.id];
  assert.deepEqual(clientTenantState(both, visible, personal.id), {
    checked: true,
    disabled: false,
    reason: null,
  });
  assert.deepEqual(toggleClientTenant(both, visible, personal.id), [
    sharedEnabled.id,
  ]);
  assert.deepEqual(toggleClientTenant(both, visible, sharedEnabled.id), [
    personal.id,
  ]);

  // Admin-disabled Shared Tenant is disabled whether unchecked or already selected.
  assert.deepEqual(
    clientTenantState([personal.id], visible, sharedDisabled.id),
    {
      checked: false,
      disabled: true,
      reason: "disabled_by_admin",
    },
  );
  assert.equal(
    toggleClientTenant([personal.id], visible, sharedDisabled.id),
    null,
  );
  assert.deepEqual(
    clientTenantState([sharedDisabled.id], visible, sharedDisabled.id),
    {
      checked: true,
      disabled: true,
      reason: "disabled_by_admin",
    },
  );
  assert.equal(
    toggleClientTenant([sharedDisabled.id], visible, sharedDisabled.id),
    null,
  );

  // Unknown Tenant IDs are rejected.
  assert.deepEqual(clientTenantState([personal.id], visible, uuid(500)), {
    checked: false,
    disabled: true,
    reason: null,
  });
  assert.equal(toggleClientTenant([personal.id], visible, uuid(500)), null);
});

test("invisible Tenant IDs are excluded from visible selection and updates", () => {
  const hiddenTenantId = uuid(777);
  const visible = [personal, sharedEnabled];

  assert.deepEqual(
    visibleSelectedTenantIds([hiddenTenantId, personal.id], visible),
    [personal.id],
  );
  // Personal is the only visible selected Tenant, so unchecking it is blocked.
  assert.deepEqual(
    clientTenantState([hiddenTenantId, personal.id], visible, personal.id),
    { checked: true, disabled: true, reason: "last_selected" },
  );
  // Checking Shared sends only visible selected Tenants.
  assert.deepEqual(
    toggleClientTenant(
      [hiddenTenantId, personal.id],
      visible,
      sharedEnabled.id,
    ),
    [personal.id, sharedEnabled.id],
  );
});

test("MCP provenance formats client name and answer source in both locales", () => {
  assert.equal(describeProvenance(null, "en-US"), null);
  assert.equal(describeProvenance(undefined, "ja-JP"), null);
  assert.equal(
    describeProvenance(
      { client_id: "https://a.test", client_name: "  " },
      "en-US",
    ),
    null,
  );

  const basic = {
    client_id: "https://claude.example.test/client.json",
    client_name: "Claude Code",
  };
  assert.deepEqual(describeProvenance(basic, "en-US"), {
    clientId: basic.client_id,
    clientName: "Claude Code",
    viaLabel: "via Claude Code",
    answerSource: null,
  });
  assert.deepEqual(describeProvenance(basic, "ja-JP"), {
    clientId: basic.client_id,
    clientName: "Claude Code",
    viaLabel: "Claude Code 経由",
    answerSource: null,
  });

  const dialog = describeProvenance(
    { ...basic, answer_source: "human_dialog" },
    "en-US",
  );
  assert.deepEqual(dialog?.answerSource, {
    source: "human_dialog",
    label: "Answered in client dialog",
    tone: "brand",
  });
  assert.equal(
    describeProvenance({ ...basic, answer_source: "human_dialog" }, "ja-JP")
      ?.answerSource?.label,
    "クライアントのダイアログで回答",
  );

  const modelTool = describeProvenance(
    { ...basic, answer_source: "model_tool" },
    "en-US",
  );
  assert.deepEqual(modelTool?.answerSource, {
    source: "model_tool",
    label: "Answered by client model",
    tone: "warning",
  });
  assert.equal(
    describeProvenance({ ...basic, answer_source: "model_tool" }, "ja-JP")
      ?.answerSource?.label,
    "クライアントのAIがツールで回答",
  );

  assert.equal(answerSourceTone("human_dialog"), "brand");
  assert.equal(answerSourceTone("model_tool"), "warning");
});
