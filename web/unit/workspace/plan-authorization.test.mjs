import assert from "node:assert/strict";
import { test } from "node:test";
import { watchAuthorization } from "../../src/plan-authorization.ts";

const fixture = (t, handlers = {}) => {
  t.mock.timers.enable({ apis: ["Date", "setTimeout"], now: 1000 });
  const events = [];
  const exchanges = [];
  const controller = new AbortController();
  t.after(() => controller.abort());
  const completed = { outcome: "connected", connection: null };
  const flow = watchAuthorization(
    {
      async received(_, input, options) {
        events.push(input.receipt ? "redeem" : "check");
        assert.equal(input.attempt_id, "current");
        if (input.receipt) exchanges.push(input.receipt);
        if (handlers.received) return handlers.received(input, options);
        return { completed: input.receipt ? completed : null };
      },
      async complete(_, input) {
        assert.equal(input.attempt_id, "current");
        exchanges.push(input.callback_url);
        if (handlers.complete) await handlers.complete();
        return completed;
      },
    },
    "alpha",
    {
      attempt_id: "current",
      listening: true,
      expires_at: new Date(11000).toISOString(),
    },
    controller.signal,
    {
      current: () => true,
      busy() {},
      completed: (result) => events.push(result.outcome),
      failed: () => events.push("failed"),
      conflict: () => events.push("conflict"),
      expired: () => events.push("expired"),
    },
  );
  const advance = async (ms = 2000) => {
    t.mock.timers.tick(ms);
    await new Promise((resolve) => setImmediate(resolve));
  };
  return { events, exchanges, flow, advance, completed };
};

for (const first of ["paste", "receipt"]) {
  test(`a slow ${first} blocks the competing completion`, async (t) => {
    const gate = Promise.withResolvers();
    const { flow, events, exchanges, advance, completed } = fixture(t, {
      complete: () => gate.promise,
      async received() {
        await gate.promise;
        return { completed };
      },
    });
    flow.receive("receipt");
    if (first === "paste") flow.paste("paste");
    await advance();
    if (first === "receipt") flow.paste("paste");
    await advance();
    gate.resolve();
    await advance(0);
    await advance();
    assert.deepEqual(exchanges, [first]);
    assert.equal(events.at(-1), "connected");
  });
}

test("a queued paste waits for a read-only poll", async (t) => {
  const gate = Promise.withResolvers();
  const { flow, exchanges, advance } = fixture(t, {
    received: () => gate.promise,
  });
  await advance();
  flow.paste("paste");
  assert.deepEqual(exchanges, []);
  gate.resolve({ completed: null });
  await advance(0);
  assert.deepEqual(exchanges, ["paste"]);
});

for (const consumed of [false, true]) {
  test(`an uncertain receipt checks the attempt before retry, consumed=${consumed}`, async (t) => {
    let calls = 0;
    const { flow, events, advance, completed } = fixture(t, {
      async received(input) {
        if (++calls === 1) throw new TypeError("response lost");
        if (consumed) throw Object.assign(new Error("gone"), { status: 409 });
        return { completed: input.receipt ? completed : null };
      },
    });
    flow.receive("proof");
    await advance();
    await advance();
    await advance();
    assert.deepEqual(
      events,
      consumed
        ? ["redeem", "check", "conflict"]
        : ["redeem", "check", "redeem", "connected"],
    );
  });
}

test("a suspended tab checks the deadline before it sends a poll", async (t) => {
  const { events, advance } = fixture(t);
  t.mock.timers.setTime(12000);
  await advance(0);
  assert.deepEqual(events, ["expired"]);
});

test("expiry aborts a request still in flight", async (t) => {
  let request;
  const { events, advance } = fixture(t, {
    received: (_, { signal }) => {
      request = signal;
      return new Promise(() => {});
    },
  });
  await advance();
  assert.equal(request.aborted, false);
  await advance(8000);
  assert.equal(request.aborted, true);
  assert.deepEqual(events, ["check", "expired"]);
});

test("a lost paste response cannot trigger a blind resubmission", async (t) => {
  const { flow, exchanges, events, advance } = fixture(t, {
    async complete() {
      throw new TypeError("response lost");
    },
    async received() {
      throw Object.assign(new Error("already consumed"), { status: 409 });
    },
  });
  flow.paste("paste");
  await advance(0);
  await advance();
  await advance();
  assert.deepEqual(exchanges, ["paste"]);
  assert.deepEqual(events, ["check", "conflict"]);
});
