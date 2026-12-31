import assert from "node:assert/strict";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { bundleForTest } from "../bundle-for-test.mjs";

const uploads = "/api/workspaces/ws/uploads";
const me = { workspace: "ws", identity: "me" };

test("a slow assembly keeps its upload and permanent conflicts are not retried", async (t) => {
  const id = "12345678-1234-4234-9234-123456789abc";
  const path = `${uploads}/${id}`;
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
        resolveDir: fileURLToPath(new URL("../../src", import.meta.url)),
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
              { filter: /^(\.\.?\/transport|tus-js-client)$/ },
              ({ path }) => ({
                path: path.split("/").at(-1),
                namespace: "fixture",
              }),
            );
            build.onLoad(
              { filter: /.*/, namespace: "fixture" },
              ({ path: module }) => ({
                contents:
                  module === "transport"
                    ? `
        export class ApiError extends Error {}
        export const apiFetch=null, authenticatedFetch=null;
        export const requests=[];
        export const sessionFetch=async (path,options)=>{
          requests.push({path,options});
          if(requests.length>7) return new Response("STORAGE_QUOTA",{status:409});
          return requests.length<=6 ? new Response(requests.length===2?"UPLOAD_RESERVATION_CHANGED":"UPLOAD_ASSEMBLING",{status:409}) : new Response(null,{status:204});
        };`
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
  assert.equal(await uploadFile(me, new File(["abc"], "a.txt")), id);
  assert.equal(attempts.length, 1);
  assert.ok(elapsed > 10000);
  assert.equal(requests.length, 7);
  for (const req of requests) {
    assert.equal(req.path, path);
    assert.equal(req.options.headers["Upload-Offset"], "3");
    assert.equal(req.options.body, undefined);
  }
  await assert.rejects(
    uploadFile(me, new File(["abc"], "b.txt")),
    /STORAGE_QUOTA/,
  );
  assert.equal(requests.length, 8);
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

test("resuming a disconnected assembly never posts a second upload", async (t) => {
  const origin = "https://example.test";
  const id = "12345678-1234-4234-9234-123456789abc";
  const path = `${uploads}/${id}`;
  const saved = new Map();
  const localStorage = {
    get length() {
      return saved.size;
    },
    key: (index) => [...saved.keys()][index],
    setItem: (key, value) => saved.set(key, value),
    getItem: (key) => saved.get(key) ?? null,
    removeItem: (key) => saved.delete(key),
  };
  for (const [key, value] of Object.entries({
    window: { location: { origin }, localStorage },
    localStorage,
  })) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, value });
    t.after(() =>
      previous
        ? Object.defineProperty(globalThis, key, previous)
        : delete globalThis[key],
    );
  }
  const { uploadFile } = await bundleForTest(import.meta.url, {
    alias: { "tus-js-client": "tus-js-client/lib/browser/index.js" },
    absWorkingDir: fileURLToPath(new URL("../..", import.meta.url)),
    stdin: {
      resolveDir: fileURLToPath(new URL("../../src", import.meta.url)),
      contents: 'export {uploadFile} from "./uploads";',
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
        export class ApiError extends Error {}
        export const apiFetch=null, authenticatedFetch=null;
        export const sessionFetch=(...args)=>fetch(...args);
      `,
          }));
        },
      },
    ],
  });
  const file = new File(["abc"], "source.pdf");
  const calls = [];
  let interrupted = true,
    overloaded = true;
  t.mock.method(globalThis, "setTimeout", (fn) => queueMicrotask(fn));
  t.mock.method(globalThis, "fetch", async (url, { method, body, headers }) => {
    calls.push([method, url, body?.size ?? 0]);
    if (method === "POST")
      return new Response(null, { status: 201, headers: { Location: path } });
    if (method === "HEAD") {
      if (!interrupted && overloaded) {
        overloaded = false;
        return new Response(null, { status: 503 });
      }
      return new Response(null, {
        headers: { "Upload-Length": "3", "Upload-Offset": "3" },
      });
    }
    if (body?.size) return new Response("UPLOAD_ASSEMBLING", { status: 409 });
    assert.equal(headers["Upload-Offset"], "3");
    if (interrupted) throw new TypeError("offline");
    return new Response(null, { status: 204 });
  });
  const started = [
    ["POST", uploads, 0],
    ["PATCH", path, 3],
    ["HEAD", path, 0],
    ["PATCH", path, 0],
  ];
  await assert.rejects(uploadFile(me, file), /offline/);
  assert.equal(saved.size, 1);
  assert.deepEqual(calls.splice(0), started);
  // Someone else in this browser starts over: the transfer is not theirs.
  await assert.rejects(uploadFile({ ...me, identity: "other" }, file));
  assert.deepEqual(calls.splice(0), started);
  interrupted = false;
  assert.equal(await uploadFile(me, file), id);
  assert.equal(saved.size, 1);
  assert.deepEqual(calls, [
    ["HEAD", path, 0],
    ["HEAD", path, 0],
    ["PATCH", path, 0],
  ]);
});
