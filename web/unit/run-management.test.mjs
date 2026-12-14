import assert from "node:assert/strict";
import test from "node:test";
import { bundleForTest } from "./bundle-for-test.mjs";

const { renderManagement, renderOutageWait } = await bundleForTest(
  import.meta.url,
  {
    entryPoints: [
      new URL("./run-management-render.tsx", import.meta.url).pathname,
    ],
  },
);

test("a decline-only holder sees no Run controls", () => {
  for (const control of ["ACTIVE", "PAUSED"]) {
    const html = renderManagement(control, false);
    assert.doesNotMatch(html, />\s*(Pause|Cancel execution|Resume)/);
  }
  assert.match(renderManagement("PAUSED", false), /Decline this call/);
  assert.match(renderManagement("ACTIVE", true), />Pause<\/button>/);
  assert.match(renderManagement("ACTIVE", true), />Cancel execution<\/button>/);
});

test("Outage Wait facts disappear when a waiting Run is paused", () => {
  const active = renderOutageWait("ACTIVE");
  assert.match(active, /Outage Wait: Decider/);
  assert.match(active, /Next try/);
  assert.equal(renderOutageWait("PAUSED"), "");
});

test("RunManagement shows summary exhaustion diagnostics only to an authorized controller", () => {
  const exhaustion = {
    pause_id: "11111111-1111-4111-8111-111111111111",
    scope: "until_accepted",
    used: 8,
    limit: 8,
    last_reduction_tokens: 9200,
    needed_tokens: 3100,
  };
  const unauthorized = renderManagement("PAUSED", false, {
    context_reason: "summary_allowance_exhausted",
    summary_exhaustion: exhaustion,
  });
  assert.doesNotMatch(unauthorized, /Summary calls used|9,200|3,100/);

  const defaultAuthorized = renderManagement("PAUSED", true, {
    context_reason: "summary_allowance_exhausted",
    summary_exhaustion: exhaustion,
  });
  assert.match(defaultAuthorized, /Until next accepted inference \(default\)/);
  assert.match(defaultAuthorized, /9,200 tokens/);
  assert.match(defaultAuthorized, /3,100 tokens/);
  assert.match(defaultAuthorized, /Resume from the original Home node/);

  const explicitAuthorized = renderManagement("PAUSED", true, {
    context_reason: "summary_allowance_exhausted",
    summary_exhaustion: { ...exhaustion, scope: "run", used: 3, limit: 3 },
  });
  assert.match(explicitAuthorized, /Run lifetime \(explicit\)/);
  assert.doesNotMatch(explicitAuthorized, /Resume from the original Home node/);
});
