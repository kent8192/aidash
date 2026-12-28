import assert from "node:assert/strict";
import test from "node:test";
import { bundleForTest } from "./bundle-for-test.mjs";

const { renderManagement } = await bundleForTest(import.meta.url, {
  entryPoints: [
    new URL("./run-management-render.tsx", import.meta.url).pathname,
  ],
});

test("a decline-only holder sees no Run controls", () => {
  for (const control of ["ACTIVE", "PAUSED"]) {
    const html = renderManagement(control, false);
    assert.doesNotMatch(html, />\s*(Pause|Cancel execution|Resume)/);
  }
  assert.match(renderManagement("PAUSED", false), /Decline this call/);
  assert.match(renderManagement("ACTIVE", true), />Pause<\/button>/);
  assert.match(renderManagement("ACTIVE", true), />Cancel execution<\/button>/);
});
