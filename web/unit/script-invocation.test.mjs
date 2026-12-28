import assert from "node:assert/strict";
import test from "node:test";
import { followInvocation, InvocationGone } from "../src/script-invocation.ts";

const call = (status, extra = {}) => ({ id: "mine", status, ...extra });

function follow(answers, options = {}) {
  const asked = { times: 0 };
  const result = followInvocation({
    load: async () => {
      asked.times += 1;
      const next = answers.shift();
      if (next instanceof Error) throw next;
      return next;
    },
    active: () => true,
    wait: async () => {},
    ...options,
  });
  return { result, asked };
}

test("a lost answer is asked again, and repeated failures are reported", async () => {
  const lost = new Error("offline");
  assert.equal((await follow([lost, call("failed")]).result).status, "failed");
  const { result, asked } = follow([lost, lost, call("failed")], {
    attempts: 2,
  });
  await assert.rejects(result, /offline/);
  assert.equal(asked.times, 2);
  // An answer in between starts the count again.
  const mixed = follow([lost, call("running"), lost, call("failed")], {
    attempts: 2,
  });
  assert.equal((await mixed.result).status, "failed");
});

test("a call nobody may read any more ends the wait at once", async () => {
  for (const before of [[], [call("running")]]) {
    const { result, asked } = follow([...before, undefined, call("succeeded")]);
    await assert.rejects(result, InvocationGone);
    assert.equal(asked.times, before.length + 1);
  }
});
