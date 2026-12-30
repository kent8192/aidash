import assert from "node:assert/strict";
import { test } from "node:test";
import {
  creditsInput,
  formatBytes,
  formatCountdown,
  formatDuration,
  formatCredits,
  formatGap,
  formatMonth,
  formatRelative,
  nameIn,
  parseCredits,
} from "../../src/format.ts";
import { minutes, NOW } from "../../tests/workspace-data.ts";

test("credits go in and out of a form without rounding away", () => {
  assert.equal(parseCredits("2.5"), 2_500_000_000);
  assert.equal(parseCredits(" "), null);
  assert.equal(creditsInput(parseCredits("0.000000001")), "1e-9");
  assert.equal(parseCredits("1e-9"), 1);
  assert.equal(creditsInput(null), "");
  for (const value of ["-1", "abc", "99999999999"])
    assert.throws(() => parseCredits(value), RangeError, value);
});

test("only a list that arrived can tell that a name is gone", () => {
  const label = (entry) => entry.label;
  const list = [{ id: "a", label: "Archive" }];
  assert.equal(nameIn(list, "a", label, "gone"), "Archive");
  assert.equal(nameIn(list, "b", label, "gone"), "gone");
  assert.equal(nameIn([], "a", label, "gone"), "gone");
  assert.equal(nameIn(undefined, "a", label, "gone"), "…");
});

test("small charges stay apart, large ones stay short", () => {
  assert.equal(formatCredits(0, "en-US"), "0.00");
  assert.equal(formatCredits(12_300_000, "en-US"), "0.0123");
  assert.equal(formatCredits(1_234_567_890_000, "en-US"), "1,234.57");
});

test("times read as people say them, in both languages", () => {
  assert.equal(formatRelative(minutes(-3), NOW, "en-US"), "3 minutes ago");
  assert.equal(formatRelative(minutes(120), NOW, "en-US"), "in 2 hours");
  assert.equal(formatRelative(minutes(-3), NOW, "ja-JP"), "3 分前");
  assert.equal(formatMonth("2026-12", "en-US"), "December 2026");
  assert.equal(formatMonth("2026-12", "ja-JP"), "2026年12月");
  assert.equal(formatGap(7200, "en-US"), "2 hours");
  assert.equal(formatGap(5400, "en-US"), "90 minutes");
  assert.equal(formatGap(61, "en-US"), "61 seconds");
});

test("a countdown stops at zero and sizes use the nearest unit", () => {
  assert.equal(formatCountdown(245_000), "4:05");
  assert.equal(formatCountdown(1), "0:01");
  assert.equal(formatCountdown(-5), "0:00");
  assert.equal(formatBytes(999, "en-US"), "999B");
  assert.equal(formatBytes(1500, "en-US"), "1.5kB");
  assert.equal(formatBytes(480_000, "en-US"), "480kB");
});

test("a duration keeps its two largest units, in the words of the language", () => {
  for (const [milliseconds, english, japanese] of [
    [400, "0.4s", "0.4秒"],
    [12_000, "12s", "12秒"],
    [200_000, "3m 20s", "3分20秒"],
    [8_460_000, "2h 21m", "2時間21分"],
  ]) {
    assert.equal(formatDuration(milliseconds, "en-US"), english);
    assert.equal(formatDuration(milliseconds, "ja-JP"), japanese);
  }
});
