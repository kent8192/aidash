import assert from "node:assert/strict";
import test from "node:test";
import { parseHandover } from "../src/collaboration/browser-handover-model.ts";

const prompt = JSON.stringify({
  reason: "example.com にログインしてください",
  run_id: "run",
  scratch_space_id: "space",
  screen_token: "secret-token",
});

test("a handover prompt yields its reason and never exposes the screen token", () => {
  assert.equal(
    parseHandover(prompt)?.reason,
    "example.com にログインしてください",
  );
  assert.equal("screen_token" in parseHandover(prompt), false);
  assert.equal(parseHandover("not json"), null);
  assert.equal(parseHandover('{"run_id":"x"}'), null);
});
