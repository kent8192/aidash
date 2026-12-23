import assert from "node:assert/strict";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { bundleForTest } from "./bundle-for-test.mjs";

test("a slow assembly keeps its upload and permanent conflicts are not retried", async (t) => {
  const id = "12345678-1234-4234-9234-123456789abc";
  const path = "/api/uploads/" + id;
  const previous = globalThis.window;
  globalThis.window = { location: { origin: "https://example.test" } };
  t.after(() => {
    if (previous === undefined) delete globalThis.window;
    else globalThis.window = previous;
  });
  const { uploadFile, requests, attempts } = await bundleForTest(
    import.meta.url,
    {
      stdin: {
        resolveDir: fileURLToPath(new URL("../src", import.meta.url)),
        contents: `
      export {uploadFile} from "./uploads";
      export {requests} from "./transport";
      export {attempts} from "tus-js-client";
    `,
      },
      plugins: [
        {
          name: "slow-assembly",
          setup(build) {
            build.onResolve(
              { filter: /^(\.\/transport|tus-js-client)$/ },
              ({ path }) => ({ path, namespace: "fixture" }),
            );
            build.onLoad(
              { filter: /.*/, namespace: "fixture" },
              ({ path: module }) => ({
                contents:
                  module === "./transport"
                    ? `
        export class ApiError extends Error {}
        export const dashboardContext=()=>null;
        export const requests=[];
        export async function sessionFetch(path,options){
          requests.push({path,options});
          return requests.length<=6 ? new Response(requests.length===2?"UPLOAD_RESERVATION_CHANGED":"UPLOAD_ASSEMBLING",{status:409}) : new Response(null,{status:204});
        }`
                    : `
        export const attempts=[];
        export class Upload {
          constructor(file,options){this.options=options;this.url="${path}";}
          async findPreviousUploads(){return [];}
          start(){attempts.push(this.options);this.options.onSuccess();}
        }`,
              }),
            );
          },
        },
      ],
    },
  );
  let elapsed = 0;
  t.mock.method(globalThis, "setTimeout", (fn, delay) => {
    elapsed += delay;
    queueMicrotask(fn);
  });
  assert.equal(await uploadFile(new File(["abc"], "a.txt")), id);
  assert.equal(attempts.length, 1);
  assert.ok(elapsed > 10000);
  assert.equal(requests.length, 7);
  for (const req of requests) {
    assert.equal(req.path, path);
    assert.equal(req.options.headers["Upload-Offset"], "3");
    assert.equal(req.options.body, undefined);
  }
  for (const [code, retry] of [
    ["UPLOAD_ASSEMBLING", true],
    ["UPLOAD_OFFSET_MISMATCH", true],
    ["UPLOAD_BUSY", true],
    ["UPLOAD_RESERVATION_CHANGED", true],
    ["BLOB_DELETING: the bytes are being removed; retry shortly", true],
    ["UPLOAD_CLAIMED", false],
    ["STORAGE_QUOTA", false],
  ]) {
    assert.equal(
      attempts[0].onShouldRetry({
        originalResponse: { getStatus: () => 409, getBody: () => code },
      }),
      retry,
      code,
    );
  }
});
