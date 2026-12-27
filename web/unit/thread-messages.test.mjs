import test from "node:test";
import assert from "node:assert/strict";
import {
  mergeMessagePages,
  attachmentWarningKey,
  attachmentWarningText,
  submissionFor,
  validAttachments,
  validRunMediaAttachments,
  runMediaAccept,
  validRunMediaRoute,
  uploadDescription,
  descriptionTooLong,
  MAX_IMAGE_DESCRIPTION_CHARS,
} from "../src/collaboration/conversation-model.ts";

const message = (id, content = id) => ({
  message: { id, content, created_at: `2026-09-23T00:00:0${id}Z` },
});

test("unreadable attachments warn before posting and a changed set warns again", () => {
  const readable = { id: "a", no_assigned_agent_can_read: false };
  const unreadable = { id: "b", no_assigned_agent_can_read: true };
  assert.equal(attachmentWarningKey([readable]), null);
  const warned = attachmentWarningKey([readable, unreadable]);
  assert.equal(warned, JSON.stringify(["a", "b"]));
  assert.notEqual(attachmentWarningKey([unreadable]), warned);
  const words = {
    attachmentUnreadable: "file",
    attachmentUnreadableAudio: "audio",
    attachmentUnreadableImage: "image",
  };
  assert.equal(attachmentWarningText("audio/ogg", words), "audio");
  assert.equal(attachmentWarningText("image/png", words), "image");
  assert.equal(attachmentWarningText("application/pdf", words), "file");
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

test("empty page list remains empty without inventing conversation data", () => {
  assert.deepEqual(mergeMessagePages([]), []);
});

test("message retry identity includes attachment order", () => {
  let n = 0;
  const key = () => String(++n);
  const first = submissionFor(null, "thread", "source", key, ["b", "a"]);
  assert.notEqual(
    submissionFor(first, "thread", "source", key, ["a", "b"]).key,
    first.key,
  );
  assert.equal(
    submissionFor(first, "thread", "source", key, ["b", "a"]).key,
    first.key,
  );
  assert.notEqual(
    submissionFor(first, "thread", "source", key, ["b"]).key,
    first.key,
  );
  assert.notEqual(
    submissionFor(first, "thread", "source", key, []).key,
    first.key,
  );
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

test("run media selection accepts only supported image and audio MIME types", () => {
  const file = { name: "evidence.png", size: 1024, type: "image/png" };
  assert.equal(validRunMediaAttachments([file]), true);
  assert.equal(
    validRunMediaAttachments([
      { ...file, name: "sound.wav", type: "audio/wav" },
    ]),
    true,
  );
  for (const type of ["", "application/pdf", "text/plain", "image/svg+xml"]) {
    assert.equal(validRunMediaAttachments([{ ...file, type }]), false);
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

test("only an image sends its trimmed Image Description", () => {
  assert.equal(
    uploadDescription("image/png", "  A red bicycle  "),
    "A red bicycle",
  );
  assert.equal(uploadDescription("image/png", "   "), undefined);
  assert.equal(uploadDescription("image/png", undefined), undefined);
  assert.equal(uploadDescription("text/plain", "Notes"), undefined);
});

test("a long Image Description is reported, not dropped, in characters", () => {
  const japanese = "画".repeat(MAX_IMAGE_DESCRIPTION_CHARS);
  assert.equal(descriptionTooLong(japanese), false);
  assert.equal(uploadDescription("image/jpeg", japanese), japanese);
  assert.equal(descriptionTooLong(`${japanese}画`), true);
  assert.equal(
    uploadDescription("image/jpeg", `${japanese}画`),
    `${japanese}画`,
  );
  assert.equal(descriptionTooLong(undefined), false);
});
