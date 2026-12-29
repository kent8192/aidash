import assert from "node:assert/strict";
import { test } from "node:test";
import { idempotentSender } from "../../src/api/errors.ts";
import { parseJson } from "../../src/json.ts";
import {
  calledService,
  examplesOf,
  fitsSource,
  replaysFor,
  SCRIPT_MAX_BYTES,
  sourceFor,
  starters,
} from "../../src/scripts/model.ts";

test("another language brings its starter, but never over written code", () => {
  assert.equal(sourceFor("typescript", ""), starters.typescript);
  assert.equal(sourceFor("shell", starters.python), starters.shell);
  const written = `${starters.python}# mine\n`;
  assert.equal(sourceFor("shell", written), written);
});

test("the size limit counts bytes, not letters", () => {
  assert.equal(SCRIPT_MAX_BYTES, 65_536);
  assert.equal(fitsSource("a".repeat(65_536)), true);
  assert.equal(fitsSource("a".repeat(65_537)), false);
  assert.equal(fitsSource("あ".repeat(21_846)), false);
});

test("a Script's input is one JSON value of any kind", () => {
  assert.deepEqual(parseJson('{"year":2026}'), { year: 2026 });
  assert.equal(parseJson("null"), null);
  assert.equal(parseJson("0"), 0);
  assert.equal(parseJson("{"), undefined);
  assert.equal(parseJson(""), undefined);
});

test("a Script that can change something cannot claim to change nothing", () => {
  assert.deepEqual(replaysFor([]), ["read_only", "idempotent", "unsafe"]);
  const reads = ["records:read", "aidash:tasks", "external:GitHub"];
  assert.equal(replaysFor(reads)[0], "read_only");
  // Another Script may write under its own name.
  for (const effect of ["records:write", "scripts:invoke"])
    assert.deepEqual(replaysFor([...reads, effect]), ["idempotent", "unsafe"]);
});

test("an effect names the Connection that it calls", () => {
  assert.equal(calledService("external:GitHub"), "GitHub");
  for (const effect of ["records:read", "aidash:files", "scripts:invoke"])
    assert.equal(calledService(effect), null);
});

test("an example ends in one JSON value or one message", () => {
  const draft = { name: " Empty ", input: "null", ends: "output" };
  const returns = { ...draft, expected: "null" };
  const fails = { ...draft, ends: "error", expected: " no input " };
  assert.deepEqual(examplesOf([returns, fails]), [
    { name: "Empty", input: null, expected_output: null },
    { name: "Empty", input: null, expected_error: "no input" },
  ]);
  // One that is not whole holds back all of them.
  for (const broken of [
    { ...returns, name: " " },
    { ...returns, input: "{" },
    { ...returns, expected: "" },
    { ...fails, expected: " " },
  ])
    assert.equal(examplesOf([returns, broken]), undefined);
  assert.equal(examplesOf([]), undefined);
});

test("a call repeated after a lost answer keeps its idempotency key", async () => {
  let next = 0;
  const send = idempotentSender(() => `key-${++next}`);
  const keys = [];
  const answer = (error) => (key) => {
    keys.push(key);
    return error ? Promise.reject(error) : Promise.resolve("done");
  };
  const failure = (status) =>
    Object.assign(new Error("refused"), {
      status,
      responseReceived: true,
      detail: {},
    });
  const content = { input: 1 };
  await assert.rejects(send(content, answer(new Error("offline"))));
  await assert.rejects(send(content, answer(failure(502))));
  assert.equal(await send(content, answer()), "done");
  assert.deepEqual(keys, ["key-1", "key-1", "key-1"]);
  // After an answer, the same content is a new call.
  await assert.rejects(send(content, answer(failure(409))));
  await send(content, answer());
  assert.deepEqual(keys.slice(3), ["key-2", "key-3"]);
  // So is changed content, even when no answer arrived.
  await assert.rejects(send(content, answer(new Error("offline"))));
  await send({ input: 2 }, answer());
  assert.deepEqual(keys.slice(5), ["key-4", "key-5"]);
});
