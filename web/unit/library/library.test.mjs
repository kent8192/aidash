import assert from "node:assert/strict";
import { test } from "node:test";
import { librarySearch } from "../../src/library/model.ts";

test("the Library opens at its files unless the address names another part", () => {
  assert.deepEqual(librarySearch({}), {});
  for (const kind of ["files", "memory", "collections"])
    assert.deepEqual(librarySearch({ kind }), { kind });
  for (const kind of ["papers", 1, null, ["memory"]])
    assert.deepEqual(librarySearch({ kind }), {}, String(kind));
});
