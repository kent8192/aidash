import assert from "node:assert/strict";
import { test } from "node:test";
import {
  applyPatch,
  cellText,
  findRecords,
  lostToNewerVersion,
  mergePatch,
  recordFields,
  violationsOf,
} from "../../src/collections/model.ts";
import { parseJsonObject } from "../../src/json.ts";
import { record, uuid } from "../../tests/workspace-data.ts";

const refused = (status, detail) =>
  Object.assign(new Error("refused"), {
    status,
    responseReceived: true,
    detail,
  });

test("an edit sends only what changed, and applying it gives the edit", () => {
  const before = {
    title: "Paper 1",
    year: 2025,
    authors: ["Ito", "Sato"],
    place: { city: "Kyoto", country: "JP" },
    draft: true,
  };
  const after = {
    place: { country: "JP", city: "Osaka" },
    title: "Paper 1",
    year: 2026,
    authors: ["Ito", "Sato"],
    tags: { kind: "review" },
  };
  const patch = mergePatch(before, after);
  assert.deepEqual(patch, {
    draft: null,
    place: { city: "Osaka" },
    year: 2026,
    tags: { kind: "review" },
  });
  assert.deepEqual(applyPatch(before, patch), after);
  assert.equal(before.year, 2025);
  // The order of keys is no change; the order of a list is.
  assert.deepEqual(
    mergePatch({ a: { x: 1, y: 2 } }, { a: { y: 2, x: 1 } }),
    {},
  );
  assert.deepEqual(mergePatch({ a: [1, 2] }, { a: [2, 1] }), { a: [2, 1] });
});

test("a save that lost to a newer version is told apart from a Rule", () => {
  assert.equal(lostToNewerVersion(refused(409, { current_version: 3 })), true);
  const unique = {
    violations: [
      { rule_id: uuid(1001), field_path: "title", message: "Must be unique" },
    ],
  };
  assert.equal(lostToNewerVersion(refused(409, unique)), false);
  assert.deepEqual(violationsOf(refused(409, unique)), unique.violations);
  assert.deepEqual(violationsOf(new Error("offline")), []);
  assert.equal(lostToNewerVersion(new Error("offline")), false);
});

test("only a JSON object is a Record", () => {
  assert.deepEqual(parseJsonObject('{"title":"Paper"}'), { title: "Paper" });
  for (const text of ["[]", "null", '"text"', "{", ""])
    assert.equal(parseJsonObject(text), undefined, text);
});

test("a table leads with the fields that have Rules", () => {
  const rows = [
    { year: 2026, title: "A" },
    { note: "x", year: 2025 },
  ];
  assert.deepEqual(
    recordFields(
      [{ field_path: "title" }, { field_path: "place.city" }],
      rows,
      4,
    ),
    ["title", "place", "year", "note"],
  );
  assert.deepEqual(recordFields([], rows, 1), ["year"]);
  assert.equal(cellText({ city: "Kyoto" }), '{"city":"Kyoto"}');
  assert.equal(cellText("Kyoto"), "Kyoto");
  assert.equal(cellText(null), "");
  assert.equal(cellText(0), "0");
});

test("a search finds Records that hold every word", () => {
  const first = record();
  const second = record({ id: uuid(1011), data: { title: "Paper 2" } });
  assert.deepEqual(findRecords([first, second], "paper"), [first, second]);
  assert.deepEqual(findRecords([first, second], " PAPER 2026 "), [first]);
});
