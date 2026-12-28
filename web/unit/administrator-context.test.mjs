import { test } from "node:test";
import assert from "node:assert/strict";
import {
  settingsSectionsFor,
  tenantContentSettingsSections,
} from "../src/collaboration/model.ts";

const deploymentOnly = { deployment: true };

test("a Deployment Administrator sees no Tenant content settings", () => {
  const sections = settingsSectionsFor(true, deploymentOnly);
  for (const hidden of Object.keys(tenantContentSettingsSections))
    assert.ok(!sections.includes(hidden), `${hidden} stays hidden`);
  assert.ok(!sections.includes("approvals"));
  assert.ok(!sections.includes("planConnections"));
  assert.ok(!sections.includes("schedules"));
});
