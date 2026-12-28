import { test } from "node:test";
import assert from "node:assert/strict";
import {
  folderFiles,
  mergeReferences,
} from "../src/capabilities/reference-folder-model.ts";

const offered = (relativePath, size = 10) => ({
  relativePath,
  size,
  file: relativePath,
});

test("hidden files, hidden folders and empty files are never offered", () => {
  assert.deepEqual(
    folderFiles([
      offered("docs/.git/config"),
      offered("docs/.gitignore"),
      offered("docs/keep/.gitkeep", 0),
      offered("docs/empty.md", 0),
      offered("docs/kept.md"),
    ]).map((file) => file.path),
    ["kept.md"],
  );
});

test("a Source never holds a Reference or a path twice", () => {
  const entry = (reference_id, path) => ({ reference_id, path });
  assert.deepEqual(
    mergeReferences(
      [entry("a", "a.md"), entry("b", "b.md")],
      [entry("a", "moved/a.md"), entry("c", "b.md")],
    ),
    [entry("a", "moved/a.md"), entry("c", "b.md")],
  );
});
