import { test } from "node:test";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { bundleForTest } from "./bundle-for-test.mjs";

const { affectedLines, SHOWN_IN_CONFIRM } = await bundleForTest(
  import.meta.url,
  {
    stdin: {
      contents: `export * from "../src/scratch-threads-confirm.ts";`,
      resolveDir: fileURLToPath(new URL(".", import.meta.url)),
    },
  },
);

const t = (key) =>
  ({
    scratchRunningTasks: "Running Tasks",
    scratchThreadsUsing: "Threads using this space",
    scratchThreadsMore: "and {n} more",
    scratchThreadsHidden: "Threads you cannot see may also use this space.",
    scratchThreadsLoadError: "Could not load the Threads using this space.",
    scratchDutiesStopping: "Duties that will stop",
    scratchDutiesHidden: "Duties you cannot see may also stop.",
    scratchDutiesLoadError: "Could not load the Duties using this space.",
  })[key] ?? key;

const cards = (n) =>
  Array.from({ length: n }, (_, i) => ({
    number: 100 - i,
    title: `Request ${i + 1}`,
  }));

test("the confirmation lists five Cards and the API's true remainder", () => {
  const lines = affectedLines(t, { cards: cards(50), total: 120 }, []);
  assert.equal(SHOWN_IN_CONFIRM, 5);
  const shown = lines.split("\n").filter((line) => line.startsWith("T-"));
  assert.deepEqual(shown, [
    "T-100 Request 1",
    "T-99 Request 2",
    "T-98 Request 3",
    "T-97 Request 4",
    "T-96 Request 5",
  ]);
  // The page cache holds 50 Cards, but the API says 120 are readable.
  assert.ok(lines.includes("and 115 more"), lines);
  assert.ok(!lines.includes("+"), lines);
  assert.ok(lines.endsWith("Threads you cannot see may also use this space."));
});

test("the remainder does not change with the page the person has reached", () => {
  const first = affectedLines(t, { cards: cards(50), total: 60 }, []);
  const later = affectedLines(t, { cards: cards(50), total: 60 }, []);
  assert.ok(first.includes("and 55 more"), first);
  assert.equal(first, later);
});

test("a short list has no remainder line", () => {
  const lines = affectedLines(t, { cards: cards(3), total: 3 }, []);
  assert.ok(!lines.includes("and "), lines);
  assert.ok(lines.includes("T-100 Request 1"), lines);
  assert.ok(lines.includes("Threads you cannot see may also use this space."));
});

test("running Tasks come first and the hidden sentence is always added", () => {
  const lines = affectedLines(t, { cards: cards(1), total: 1 }, [
    "task-a",
    "task-b",
  ]);
  assert.ok(lines.startsWith("\n\nRunning Tasks\ntask-a\ntask-b\n"), lines);
  assert.ok(lines.endsWith("Threads you cannot see may also use this space."));
  assert.ok(
    affectedLines(t, { cards: [], total: 0 }, []).includes(
      "Threads you cannot see",
    ),
  );
});

test("a list that could not be read is said, and confirming stays possible", () => {
  const lines = affectedLines(t, null, ["task-a"]);
  assert.ok(
    lines.includes("Could not load the Threads using this space."),
    lines,
  );
  assert.ok(lines.includes("task-a"), lines);
  assert.ok(lines.endsWith("Threads you cannot see may also use this space."));
});

test("a delete lists the Duties it stops after the Threads (#1377)", () => {
  const duties = {
    duties: Array.from({ length: 6 }, (_, i) => ({ title: `Duty ${i + 1}` })),
    total: 8,
  };
  const lines = affectedLines(t, { cards: cards(1), total: 1 }, [], duties);
  const parts = lines.split("Duties that will stop\n");
  assert.equal(parts.length, 2, lines);
  assert.ok(parts[0].includes("T-100 Request 1"), lines);
  assert.ok(
    parts[1].startsWith("Duty 1\nDuty 2\nDuty 3\nDuty 4\nDuty 5\nand 3 more"),
    lines,
  );
  assert.ok(!parts[1].includes("Duty 6"), lines);
  assert.ok(lines.endsWith("Duties you cannot see may also stop."));
});

test("a clear never mentions Duties; a failed Duty read is said", () => {
  const clear = affectedLines(t, { cards: [], total: 0 }, []);
  assert.ok(!clear.includes("Duties"), clear);
  const failed = affectedLines(t, { cards: [], total: 0 }, [], null);
  assert.ok(
    failed.includes("Could not load the Duties using this space."),
    failed,
  );
  assert.ok(failed.endsWith("Duties you cannot see may also stop."));
  const none = affectedLines(t, { cards: [], total: 0 }, [], {
    duties: [],
    total: 0,
  });
  assert.ok(!none.includes("Duties that will stop"), none);
  assert.ok(none.endsWith("Duties you cannot see may also stop."));
});
