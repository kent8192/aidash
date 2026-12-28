import assert from "node:assert/strict";
import test from "node:test";
import {
  parseBlockedReasonsFromError,
  parseGrantList,
  parsePromotionPreview,
} from "../src/memory-promotion-model.ts";

test("parseBlockedReasonsFromError extracts typed codes from detail and message", () => {
  assert.deepEqual(
    parseBlockedReasonsFromError({
      message: "forbidden",
      detail: { blocked_reasons: ["memory_document_restricted", "unknown"] },
    }),
    ["memory_document_restricted"],
  );
  assert.deepEqual(
    parseBlockedReasonsFromError(
      new Error(
        "episode_promotion_blocked:memory_document_restricted,external_call_dependency",
      ),
    ),
    ["memory_document_restricted", "external_call_dependency"],
  );
  assert.deepEqual(parseBlockedReasonsFromError(new Error("forbidden")), []);
});

test("parsePromotionPreview and parseGrantList validate responses", () => {
  const preview = parsePromotionPreview({
    source: { kind: "run", run_id: "r1" },
    source_id: "s1",
    source_revision: 1,
    target: { kind: "node", node: "alpha" },
    target_node: "alpha",
    title: "Title",
    markdown: "# Episode",
    topic: "ops",
    phase1_ready: true,
    promotable: true,
    blocked_reasons: [],
    blocked_messages: [],
  });
  assert.equal(preview.promotable, true);
  assert.throws(() => parsePromotionPreview({ bad: true }));

  const grants = parseGrantList({
    grants: [
      {
        grant_id: "g1",
        source_id: "s1",
        source_revision: 1,
        source_kind: "run",
        origin_run_id: "r1",
        thread_id: "t1",
        scope_kind: "node",
        node: "alpha",
        document_id: "d1",
        title: "Title",
        granted_by: "alice",
        granted_at: "2026-12-19T00:00:00Z",
        revoked_at: null,
      },
    ],
  });
  assert.equal(grants.length, 1);
  assert.equal(grants[0].grant_id, "g1");
});
