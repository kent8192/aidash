import assert from "node:assert/strict";
import test from "node:test";
import {
  HANDOVER_SECONDS,
  countdown,
  errorCode,
  handoverErrorKey,
  parseHandover,
  requestText,
  secondsLeft,
} from "../src/collaboration/browser-handover-model.ts";
import {
  mySigninPath,
  personSigninsPath,
  signinsPath,
} from "../src/site-signins-model.ts";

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

test("notices show the reason for a handover and the prompt for other kinds", () => {
  assert.equal(
    requestText({ kind: "BROWSER_HANDOVER", prompt }),
    "example.com にログインしてください",
  );
  assert.equal(requestText({ kind: "BROWSER_HANDOVER", prompt: "oops" }), "");
  assert.equal(requestText({ kind: "QUESTION", prompt: "plain" }), "plain");
});

test("the countdown runs 1800 seconds from creation and stops at zero", () => {
  const created = "2026-11-29T00:00:00Z";
  const start = Date.parse(created);
  assert.equal(secondsLeft(created, start), HANDOVER_SECONDS);
  assert.equal(secondsLeft(created, start + 1_790_500), 10);
  assert.equal(secondsLeft(created, start + 1_800_000), 0);
  assert.equal(secondsLeft(created, start + 9_000_000), 0);
  assert.equal(secondsLeft("garbage", start), 0);
  assert.equal(countdown(1800), "30:00");
  assert.equal(countdown(65), "1:05");
  assert.equal(countdown(-3), "0:00");
});

test("open errors map to specific messages by code, then by status", () => {
  assert.equal(
    handoverErrorKey(409, "BROWSER_HANDOVER_ANSWERED"),
    "handoverAnswered",
  );
  assert.equal(
    handoverErrorKey(409, "BROWSER_HANDOVER_EXPIRED"),
    "handoverExpired",
  );
  assert.equal(
    handoverErrorKey(409, "BROWSER_UNAVAILABLE"),
    "handoverBrowserUnavailable",
  );
  assert.equal(
    handoverErrorKey(409, "PREVIEW_UNAVAILABLE"),
    "handoverPreviewUnavailable",
  );
  assert.equal(handoverErrorKey(403, undefined), "handoverNotYou");
  assert.equal(handoverErrorKey(404, undefined), "handoverMissing");
  assert.equal(handoverErrorKey(500, undefined), "handoverOpenFailed");
  assert.equal(errorCode({ code: "A" }), "A");
  assert.equal(errorCode({ error: { code: "B" } }), "B");
  assert.equal(errorCode({ error: "C" }), "C");
  assert.equal(errorCode(undefined), undefined);
});

test("Saved Site Sign-in paths encode tenant, domain and subject", () => {
  assert.equal(signinsPath("t 1"), "/api/tenants/t%201/site-signins");
  assert.equal(
    mySigninPath("t", "a.example.com"),
    "/api/tenants/t/site-signins/mine/a.example.com",
  );
  assert.equal(
    personSigninsPath("t", "a/b"),
    "/api/tenants/t/site-signins?subject=a%2Fb",
  );
});
