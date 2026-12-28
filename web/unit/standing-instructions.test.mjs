import assert from "node:assert/strict";
import test from "node:test";
import {
  MAX_STANDING_INSTRUCTIONS_BYTES,
  standingInstructionsProblems,
  utf8Bytes,
} from "../src/standing-instructions-model.ts";

test("bytes are counted in UTF-8, as the server counts them", () => {
  assert.equal(utf8Bytes("日本語"), 9);
  const japanese = "あ".repeat(
    Math.floor(MAX_STANDING_INSTRUCTIONS_BYTES / 3) + 1,
  );
  assert.deepEqual(standingInstructionsProblems(japanese), ["too_long"]);
});
