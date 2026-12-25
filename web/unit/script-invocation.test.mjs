import assert from "node:assert/strict";
import test from "node:test";
import { followInvocation } from "../src/script-invocation.ts";

const page = (status, extra = {}) => [
  { id: "other", status: "succeeded" },
  { id: "mine", status, ...extra },
];

function follow(answers, options = {}) {
  const seen = [];
  const result = followInvocation({
    id: "mine",
    load: async () => {
      const next = answers.shift();
      if (next instanceof Error) throw next;
      return next;
    },
    onPage: (items) => seen.push(items),
    active: () => true,
    wait: async () => {},
    ...options,
  });
  return { result, seen };
}

test("a started call is followed until it ends", async () => {
  const { result, seen } = follow([
    page("running"),
    page("running"),
    page("succeeded", { output: null }),
  ]);
  assert.deepEqual(await result, {
    id: "mine",
    status: "succeeded",
    output: null,
  });
  assert.equal(seen.length, 3);
});

test("every other end stops the wait with its reason", async () => {
  for (const status of ["refused", "failed", "cancelled", "uncertain"]) {
    const { result } = follow([page(status, { error: "why" })]);
    assert.equal((await result).error, "why");
  }
});

test("a lost answer is asked again, and repeated failures are reported", async () => {
  const lost = new Error("offline");
  assert.equal((await follow([lost, page("failed")]).result).status, "failed");
  await assert.rejects(
    follow([lost, lost, page("failed")], { attempts: 2 }).result,
    /offline/,
  );
});

test("a panel that closed stops asking", async () => {
  let active = true;
  const { result, seen } = follow([page("running"), page("succeeded")], {
    active: () => active,
    wait: async () => {
      active = false;
    },
  });
  assert.equal(await result, null);
  assert.equal(seen.length, 1);
});
