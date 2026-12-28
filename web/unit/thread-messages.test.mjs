import test from "node:test";
import assert from "node:assert/strict";
import {
  mergeMessagePages,
  submissionFor,
  validAttachments,
  runMediaAccept,
  validRunMediaRoute,
} from "../src/collaboration/conversation-model.ts";

const message = (id, content = id) => ({
  message: { id, content, created_at: `2026-09-23T00:00:0${id}Z` },
});

test("history is chronological and refreshed messages win over older pages", () => {
  const pages = [
    { messages: [message("2", "new"), message("3")] },
    { messages: [message("1"), message("2", "old")] },
  ];
  assert.deepEqual(
    mergeMessagePages(pages).map((item) => [
      item.message.id,
      item.message.content,
    ]),
    [
      ["1", "1"],
      ["2", "new"],
      ["3", "3"],
    ],
  );
});

test("identical retry keeps its key and another Thread cannot reuse it", () => {
  let n = 0;
  const key = () => String(++n);
  const first = submissionFor(null, "channel", "  hello  ", key);
  assert.equal(first.content, "hello");
  assert.equal(submissionFor(first, "channel", "hello", key).key, first.key);
  for (const [thread, content] of [
    ["other-channel", "hello"],
    ["channel", "changed"],
  ]) {
    assert.notEqual(submissionFor(first, thread, content, key).key, first.key);
  }
});

test("attachment validation rejects empty and unsafe selections but no size or count", () => {
  const file = { name: "evidence.txt", size: 8 * 1024 * 1024 };
  assert.equal(validAttachments([{ ...file, size: 1024 * 1024 + 1 }]), true);
  assert.equal(validAttachments([file]), true);
  // A whole book and many files are allowed (#1168 decision 12).
  assert.equal(validAttachments([{ ...file, size: 182 * 1024 * 1024 }]), true);
  assert.equal(validAttachments(Array(9).fill(file)), true);
  for (const bad of [
    { ...file, size: 0 },
    { ...file, name: "" },
    { ...file, name: "../secret.txt" },
    { ...file, name: "a\\b" },
    { ...file, name: "bad\nname" },
    { ...file, name: "語".repeat(86) },
  ]) {
    assert.equal(validAttachments([bad]), false);
  }
});

test("run media routes require one current route for every selected format", () => {
  const routes = [["image/png"], ["audio/wav", "audio/x-wav"]];
  assert.equal(runMediaAccept(routes), "image/png,audio/wav,audio/x-wav");
  assert.equal(validRunMediaRoute([{ type: "image/png" }], routes), true);
  assert.equal(validRunMediaRoute([{ type: "audio/x-wav" }], routes), true);
  assert.equal(
    validRunMediaRoute([{ type: "image/png" }, { type: "audio/wav" }], routes),
    false,
  );
  assert.equal(validRunMediaRoute([{ type: "image/png" }], []), false);
  assert.equal(runMediaAccept([["application/pdf"]]), "");
});

test("participants keep node and version identity and prefer a still-active run", async () => {
  const { channelAgents } = await import(
    "../src/collaboration/thread-model.ts"
  );
  const located = (node, id, phase, updated_at, version = "1.0.0") => ({
    node,
    run: {
      id,
      agent_id: "researcher",
      agent_version: version,
      phase,
      updated_at,
    },
  });
  const runs = [
    located("home", "recent-done", "COMPLETED", "2026-09-24T12:00:00Z"),
    located("home", "active", "THINKING", "2026-09-24T11:00:00Z"),
    located("peer", "remote", "COMPLETED", "2026-09-24T10:00:00Z"),
    located(
      "home",
      "new-version",
      "COMPLETED",
      "2026-09-24T09:00:00Z",
      "2.0.0",
    ),
  ];
  assert.deepEqual(
    channelAgents(runs).map((item) => item.run.id),
    ["active", "remote", "new-version"],
  );
  assert.equal(runs[0].run.id, "recent-done");
});
