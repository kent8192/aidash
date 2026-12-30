import assert from "node:assert/strict";
import { test } from "node:test";
import { explainNative } from "../../src/desktop-errors.ts";

test("what the desktop app reports is read in the person's language", () => {
  const english = "Server rejected authentication (503).";
  assert.equal(explainNative(english, "en-US"), english);
  assert.equal(
    explainNative(english, "ja-JP"),
    "サーバーが認証リクエストを拒否しました（503）。",
  );
  // What nobody translated still says more than nothing.
  assert.equal(explainNative("Disk is on fire", "ja-JP"), "Disk is on fire");
  // A text is taken as a whole, or a longer one could be cut short.
  const longer = "Selected server profile was not found.: production";
  assert.equal(explainNative(longer, "ja-JP"), longer);
});
