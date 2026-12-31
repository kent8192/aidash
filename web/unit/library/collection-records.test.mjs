import assert from "node:assert/strict";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { findRecords } from "../../src/collections/model.ts";
import { record, uuid } from "../../tests/workspace-data.ts";
import { bundleForTest } from "../bundle-for-test.mjs";

const source = fileURLToPath(new URL("../../src", import.meta.url));
/** The API client, with the server in the place of the network. */
const { api, serve } = await bundleForTest(import.meta.url, {
  stdin: {
    resolveDir: source,
    contents: `
      export {api} from "./api/client";
      export {serve} from "./transport";
    `,
  },
  plugins: [
    {
      name: "transport",
      setup(build) {
        build.onResolve({ filter: /^\.\.?\/transport$/ }, () => ({
          path: "transport",
          namespace: "fixture",
        }));
        build.onLoad({ filter: /.*/, namespace: "fixture" }, () => ({
          contents: `
            let server;
            export const serve = (next) => { server = next; };
            export const apiFetch = async (url, options = {}) =>
              server(new URL(url, "http://aidash.test"), options);
            export const authenticatedFetch = apiFetch;`,
        }));
      },
    },
  ],
});

/** Pages as `server/src/registry/collections/query.rs` cuts them. */
const DEFAULT_PAGE_LIMIT = 100;
const serverWith = (records) => {
  const pages = [];
  serve(({ pathname, searchParams }) => {
    assert.equal(pathname, "/api/workspaces/w/collections/papers/records");
    const offset = Number(searchParams.get("offset") ?? 0);
    const limit = Number(searchParams.get("limit") ?? DEFAULT_PAGE_LIMIT);
    pages.push({ limit, offset });
    return records.slice(offset, offset + limit);
  });
  return pages;
};
const papers = (count) =>
  Array.from({ length: count }, (_, at) =>
    record({ id: uuid(2000 + at), data: { title: `Paper #${at + 1}` } }),
  );

test("collection_over_100_records_loads_and_searches_all_pages", async () => {
  const stored = papers(150);
  serverWith(stored);
  const loaded = await api.collections.allRecords("w", "papers");
  assert.deepEqual(
    loaded.map(({ data }) => data.title),
    stored.map(({ data }) => data.title),
  );
  assert.deepEqual(
    findRecords(loaded, "#150").map(({ data }) => data.title),
    ["Paper #150"],
  );
  // The one that is added next is there after the next read, too.
  stored.push(...papers(151).slice(150));
  const again = await api.collections.allRecords("w", "papers");
  assert.equal(again.length, 151);
  assert.equal(findRecords(again, "#151").length, 1);
});

test("a Collection is read page by page until one is not full", async () => {
  for (const [count, offsets] of [
    [0, [0]],
    [499, [0]],
    [500, [0, 500]],
    [1200, [0, 500, 1000]],
  ]) {
    const pages = serverWith(papers(count));
    const loaded = await api.collections.allRecords("w", "papers");
    assert.equal(loaded.length, count);
    assert.deepEqual(
      pages,
      offsets.map((offset) => ({ limit: 500, offset })),
      String(count),
    );
  }
});

test("a Record that moves to the next page meanwhile is not shown twice", async () => {
  const stored = papers(600);
  let reads = 0;
  serve(({ searchParams }) => {
    // Somebody restores an old Record between the two reads.
    if (reads++ === 1) stored.unshift(record({ id: uuid(9000) }));
    const offset = Number(searchParams.get("offset"));
    return stored.slice(offset, offset + Number(searchParams.get("limit")));
  });
  const ids = (await api.collections.allRecords("w", "papers")).map(
    ({ id }) => id,
  );
  assert.equal(ids.length, 600);
  assert.equal(new Set(ids).size, ids.length);
});

test("leaving the screen ends the reading of the pages", async () => {
  const pages = serverWith(papers(1200));
  const leaving = new AbortController();
  serve((url, { signal }) => {
    pages.push(Number(url.searchParams.get("offset")));
    leaving.abort();
    signal.throwIfAborted();
    return papers(500);
  });
  await assert.rejects(
    api.collections.allRecords("w", "papers", { signal: leaving.signal }),
    { name: "AbortError" },
  );
  assert.deepEqual(pages, [0]);
});

test("one page can be asked for by itself", async () => {
  const pages = serverWith(papers(150));
  const page = await api.collections.records("w", "papers", {
    limit: 20,
    offset: 140,
  });
  assert.deepEqual(
    page.map(({ data }) => data.title),
    papers(150)
      .slice(140)
      .map(({ data }) => data.title),
  );
  assert.equal((await api.collections.records("w", "papers")).length, 100);
  assert.deepEqual(pages, [
    { limit: 20, offset: 140 },
    { limit: 100, offset: 0 },
  ]);
});
