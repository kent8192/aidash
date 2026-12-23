import { test } from "node:test";
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { bundleForTest } from "./bundle-for-test.mjs";

test("queue changes target the Thread route and preserve the expected revision", async () => {
  const { setQueueLimit } = await bundleForTest(import.meta.url, {
    entryPoints: [
      fileURLToPath(new URL("../src/topology/api.ts", import.meta.url)),
    ],
    plugins: [
      {
        name: "record-api-request",
        setup(build) {
          build.onResolve(
            { filter: /^\.\.\/(transport|generated\/aidash)$/ },
            ({ path }) => ({ path, namespace: "fixture" }),
          );
          build.onLoad({ filter: /.*/, namespace: "fixture" }, () => ({
            contents: `
            export const apiFetch = (path, options) => ({path, options});
            export const getRegistryPlaybookImportUrl = null;
            export const tenantConductorModelUpdate = null;
            export const threadPlaybookDraft = null;
          `,
          }));
        },
      },
    ],
  });
  for (const change of [
    { expected_revision: 0, max_concurrency: 3, why_limit: "capacity" },
    { expected_revision: 1 },
  ]) {
    const { path, options } = await setQueueLimit("a/b", "x y", change);
    assert.equal(path, "/api/threads/a%2Fb/queues/x%20y/limit");
    assert.equal(options.method, "PUT");
    assert.deepEqual(JSON.parse(options.body), change);
  }
});
