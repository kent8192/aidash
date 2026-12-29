import assert from "node:assert/strict";
import { test } from "node:test";
import { findFiles, isFolder, pathIn } from "../../src/files/model.ts";
import {
  groupArtifacts,
  isVersion,
  refOf,
  siblingArtifact,
} from "../../src/tasks/artifacts-model.ts";
import {
  artifact,
  file,
  minutes,
  secondRun,
  uuid,
} from "../../tests/workspace-data.ts";

test("an upload keeps its name under the folder, inside the Workspace", () => {
  assert.equal(pathIn("", "paper.pdf"), "paper.pdf");
  assert.equal(pathIn("/papers/ 2026/", "paper.pdf"), "papers/2026/paper.pdf");
  assert.equal(isFolder("papers/2026"), true);
  assert.equal(isFolder(""), true);
  for (const folder of ["..", "papers/../..", "./papers", "papers\\2026"])
    assert.equal(isFolder(folder), false, folder);
});

test("files are found by every word of their path", () => {
  const files = [
    file({ path: "papers/zebra.pdf" }),
    file({ path: "papers/ant.pdf" }),
    file({ path: "notes/ant.md" }),
  ];
  assert.deepEqual(
    findFiles(files, "").map(({ path }) => path),
    ["notes/ant.md", "papers/ant.pdf", "papers/zebra.pdf"],
  );
  assert.deepEqual(
    findFiles(files, "ANT papers").map(({ path }) => path),
    ["papers/ant.pdf"],
  );
});

test("every published version stays, the newest shown first", () => {
  const first = artifact();
  const second = artifact({ version: 2, created_at: minutes(-5) });
  const other = artifact({ id: uuid(501), created_at: minutes(-10) });
  assert.deepEqual(groupArtifacts([first, other, second]), [
    { id: first.id, versions: [second, first] },
    { id: other.id, versions: [other] },
  ]);
  assert.deepEqual(refOf(second), { artifact_id: first.id, version: 2 });
  assert.equal(isVersion(first, refOf(first)), true);
  assert.equal(isVersion(first, refOf(second)), false);
});

test("an image in an Artifact is what its author had beside it", () => {
  const report = artifact({ name: "out/report.md", created_at: minutes(-10) });
  const image = (id, given) =>
    artifact({ id: uuid(id), name: "out/chart.png", ...given });
  const seen = image(510, { created_at: minutes(-12) });
  const all = [
    report,
    image(511, { created_at: minutes(-14) }),
    seen,
    image(512, { created_at: minutes(-3) }),
    image(513, { created_at: minutes(-11), author_run_id: secondRun }),
  ];
  assert.equal(siblingArtifact(all, report, "chart.png"), seen);
  assert.equal(siblingArtifact(all, report, "../out/chart.png"), seen);
  assert.equal(siblingArtifact(all, report, "missing.png"), null);
  assert.equal(siblingArtifact(all, report, "https://a.test/x.png"), null);
});
