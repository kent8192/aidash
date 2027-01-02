import { deepStrictEqual, rejects, throws } from "node:assert/strict";
import { AidashError, WorkspaceClient } from "./aidash/mod.ts";

const ws = "00000000-0000-0000-0000-000000000001";
const base = "/api/workspaces/" + ws;

const client = (origin: string, workspace = ws) => {
  const values = { AIDASH_WORKSPACE_ID: workspace, AIDASH_API_URL: origin };
  const before = Object.keys(values).map(
    (name) => [name, Deno.env.get(name)] as const,
  );
  try {
    for (const [key, value] of Object.entries(values)) Deno.env.set(key, value);
    return new WorkspaceClient();
  } finally {
    for (const [key, value] of before) {
      if (value === undefined) Deno.env.delete(key);
      else Deno.env.set(key, value);
    }
  }
};

Deno.test(
  "Workspace reads, conditional edits, conflict and exact replay over HTTP",
  async () => {
    const requests: unknown[] = [];
    const accepted = { id: "r", version: 2 };
    const replies = [
      Response.json([{ id: "job" }]),
      Response.json([{ id: "book", version: 5 }]),
      new Response(new Uint8Array([0, 255])),
      Response.json([{ slug: "jobs" }]),
      Response.json([]),
      Response.json({ id: "r", version: 1 }, { status: 201 }),
      Response.json(accepted),
      Response.json({ current_version: 2 }, { status: 409 }),
      Response.json(accepted),
      Response.json({ output: null }),
    ];
    await using server = Deno.serve(
      {
        hostname: "127.0.0.1",
        port: 0,
        onListen() {},
      },
      async (request) => {
        requests.push([
          request.method,
          new URL(request.url).pathname,
          request.body ? await request.json() : null,
        ]);
        return replies.shift() ?? new Response(null, { status: 404 });
      },
    );
    const sdk = client(`http://127.0.0.1:${server.addr.port}`);
    deepStrictEqual(await sdk.readProduct("tasks"), [{ id: "job" }]);
    await sdk.artifacts("task");
    const file = await sdk.artifactContent("book", 5);
    deepStrictEqual(
      new Uint8Array(await file.arrayBuffer()),
      new Uint8Array([0, 255]),
    );
    await sdk.collections();
    await sdk.records("jobs");
    await sdk.createRecord("jobs", { id: "job" }, { idempotencyKey: "create" });
    const edit = (key: string) =>
      sdk.updateRecord(
        "jobs",
        "r",
        { paid: true },
        {
          expectedVersion: 1,
          idempotencyKey: key,
        },
      );
    deepStrictEqual(await edit("edit"), accepted);
    await rejects(edit("stale"), (err: unknown) => {
      if (!(err instanceof AidashError) || err.status !== 409) return false;
      deepStrictEqual(err.details, { current_version: 2 });
      return true;
    });
    deepStrictEqual(await edit("edit"), accepted);
    await sdk.invokeScript("import", null, {
      version: "1.2.0",
      idempotencyKey: "invoke",
    });
    const records = base + "/collections/jobs/records";
    deepStrictEqual(requests, [
      ["GET", base + "/tasks", null],
      ["GET", base + "/tasks/task/artifacts", null],
      ["GET", base + "/artifacts/book/versions/5/content", null],
      ["GET", base + "/collections", null],
      ["GET", records, null],
      [
        "POST",
        records,
        {
          expected_version: 0,
          data: { id: "job" },
          idempotency_key: "create",
        },
      ],
      ...["edit", "stale", "edit"].map((idempotency_key) => [
        "PATCH",
        records + "/r",
        { expected_version: 1, patch: { paid: true }, idempotency_key },
      ]),
      [
        "POST",
        base + "/scripts/import/invoke",
        {
          input: null,
          version: "1.2.0",
          idempotency_key: "invoke",
        },
      ],
    ]);
  },
);

Deno.test(
  "missing scope, invalid routes and unconditional writes fail before dispatch",
  () => {
    for (const scope of ["", "..", "ws/other", "%2e%2e"]) {
      throws(() => client("http://127.0.0.1", scope), TypeError);
    }
    throws(() => client("http://127.0.0.1/another"), TypeError);
    const sdk = client("http://127.0.0.1");
    throws(() => sdk.records("../outside"), TypeError);
    throws(
      () => sdk.createRecord("jobs", {}, { idempotencyKey: " " }),
      TypeError,
    );
    for (const expectedVersion of [0, -1, 1.5, Number.NaN]) {
      throws(
        () =>
          sdk.updateRecord(
            "jobs",
            "r",
            {},
            {
              expectedVersion,
              idempotencyKey: "key",
            },
          ),
        TypeError,
      );
    }
  },
);
