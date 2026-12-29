import assert from "node:assert/strict";
import { test } from "node:test";
import { noteDraft, orderNotes, parseTags } from "../../src/memory/model.ts";
import { minutes, note, taskId, uuid } from "../../tests/workspace-data.ts";

test("notes stand equal: only the last change orders them", () => {
  const written = note({ updated_at: minutes(-30) });
  const learned = note({
    id: uuid(801),
    updated_by_kind: "dreaming",
    source: { kind: "task", id: taskId, version: 1 },
    updated_at: minutes(-10),
  });
  const agent = note({
    id: uuid(802),
    updated_by_kind: "agent",
    revision: 7,
    updated_at: minutes(-20),
  });
  assert.deepEqual(orderNotes([written, agent, learned]), [
    learned,
    agent,
    written,
  ]);
  // The same three with their writers swapped keep the same order.
  const swapped = [
    { ...written, updated_by_kind: "dreaming" },
    { ...agent, updated_by_kind: "person" },
    { ...learned, updated_by_kind: "agent" },
  ];
  assert.deepEqual(
    orderNotes(swapped).map(({ id }) => id),
    [learned.id, agent.id, written.id],
  );
});

test("an edit sends the note's own text and claims nothing about its truth", () => {
  assert.deepEqual(noteDraft(null), { title: "", body: "", tags: [] });
  assert.deepEqual(noteDraft(note({ updated_by_kind: "dreaming" })), {
    title: "Citation style",
    body: "Use numbers in square brackets.",
    tags: ["writing"],
  });
});

test("tags are split at either comma, without blanks or repeats", () => {
  assert.deepEqual(parseTags(" writing, 引用、writing ,, "), [
    "writing",
    "引用",
  ]);
  assert.deepEqual(parseTags(""), []);
});
