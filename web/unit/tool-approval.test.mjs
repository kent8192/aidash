import { test } from "node:test";
import assert from "node:assert/strict";
import {
  copyLabel,
  isToolCard,
  toolGrantScope,
  toolLabel,
  toolStateText,
} from "../src/capabilities/tool-approval-model.ts";

const card = {
  kind: "tool_call",
  state: "pending",
  tool: "crm",
  version: "1.0.0",
  operation: "invoke",
  expires_at: "2099-01-01T00:00:00Z",
  targets: ["tool:crm@1.0.0#invoke"],
  agent_id: "researcher",
  agent_version: "1.0.0",
  requester: "alice",
};
const when = (value) => value ?? "";

const pluginCard = {
  ...card,
  tool: "agent-plugin:acme/docs/search",
  version: `sha256:${"0123456789abcdef".repeat(4)}`,
  targets: [],
  plugin_tool: {
    plugin: "acme",
    server: "docs",
    tool: "search",
    digest: `sha256:${"0123456789abcdef".repeat(4)}`,
  },
};

test("a plugin tool is named by its plugin, server, tool and copy, not by a definition", () => {
  assert.equal(isToolCard(pluginCard), true);
  assert.equal(toolLabel(pluginCard), "acme/docs/search@0123456789ab");
  assert.equal(copyLabel(pluginCard.plugin_tool.digest), "0123456789ab");
  assert.equal(copyLabel("0123456789abcdef"), "0123456789ab");
  assert.match(
    toolGrantScope(pluginCard, false),
    /acme\/docs\/search@0123456789ab/,
  );
  assert.match(
    toolStateText({ ...pluginCard, state: "blocked" }, true, when),
    /acme\/docs\/search@0123456789ab/,
  );
});
