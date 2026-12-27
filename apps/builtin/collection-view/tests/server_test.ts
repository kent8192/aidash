import {
  buildMergePatch,
  coerceFieldValue,
  columnKeyFromValue,
  columnLabelFromKey,
} from "../domain/model.ts";
import { extractMoveFromSubmission } from "../domain/submission.ts";
import { escapeHtml } from "../lib/html.ts";
import { createHandler } from "../server.ts";

const RECORD_ID = "11111111-1111-4111-8111-111111111111";

function assert(
  condition: unknown,
  message = "expected condition to be truthy",
): asserts condition {
  if (!condition) throw new Error(`Assertion failed: ${message}`);
}

function assertEquals<T>(actual: T, expected: T, message = ""): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    throw new Error(`${message ? message + ": " : ""}expected ${e}, got ${a}`);
  }
}

interface RecordedCall {
  query: string;
  variables: Record<string, unknown>;
  authorization: string | null;
  viewerTokenHeader: string | null;
}

function makeMockFetch(
  placement: Record<string, unknown>,
  resolver: (query: string, variables: Record<string, unknown>) => Response,
): { calls: RecordedCall[]; fetch: typeof globalThis.fetch } {
  const calls: RecordedCall[] = [];
  const fetchFn: typeof globalThis.fetch = async (input, init) => {
    const url = typeof input === "string" ? input : input.toString();
    assert(url.endsWith("/api/app"), `expected /api/app call, got ${url}`);
    const headers = new Headers(init?.headers);
    const body = JSON.parse(String(init?.body ?? "{}")) as {
      query: string;
      variables?: Record<string, unknown>;
    };
    calls.push({
      query: body.query,
      variables: body.variables ?? {},
      authorization: headers.get("authorization"),
      viewerTokenHeader: headers.get("x-aidash-viewer-token"),
    });
    if (body.query.includes("placementSettings")) {
      return Response.json({
        data: { placementSettings: placement },
      });
    }
    return resolver(body.query, body.variables ?? {});
  };
  return { calls, fetch: fetchFn };
}

Deno.test("escapeHtml neutralizes XSS characters", () => {
  assertEquals(
    escapeHtml(`<script>alert("x")</script>'&`),
    "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&#39;&amp;",
  );
});

Deno.test(
  "buildMergePatch preserves sibling nested fields and rejects __proto__",
  () => {
    assertEquals(buildMergePatch("meta.owner", "alice"), {
      meta: { owner: "alice" },
    });
    let threw = false;
    try {
      buildMergePatch("__proto__.polluted", true);
    } catch {
      threw = true;
    }
    assert(threw, "expected prototype pollution segment to throw");
  },
);

Deno.test(
  "rejects requests without viewer token and never leaks token",
  async () => {
    const mock = makeMockFetch(
      {
        node: "node-a",
        name: "Items",
        settings: { view: "table", collection: "items" },
      },
      () => Response.json({ data: {} }),
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const res = await handler(new Request("http://app.local/view"));
    assertEquals(res.status, 401);
    assertEquals(mock.calls.length, 0);
  },
);

Deno.test(
  "table view ignores spoofed query settings and escapes Record XSS payloads",
  async () => {
    const secretToken = "vt-secret-token-123";
    const mock = makeMockFetch(
      {
        placementId: "p-1",
        node: "trusted-node",
        name: "Invoices",
        settings: {
          view: "table",
          collection: "invoices",
          fields: ["title", "meta.owner"],
          filter: {
            condition: {
              field: "open",
              value_type: "boolean",
              op: "exact",
              value: true,
            },
          },
          sort: [{ field: "title", value_type: "text", direction: "asc" }],
        },
      },
      (query, variables) => {
        assert(query.includes("CollectionRecords"));
        assertEquals(variables.node, "trusted-node");
        assertEquals(variables.collectionName, "invoices");
        assertEquals(variables.sort, [
          { field: "title", valueType: "TEXT", direction: "ASC" },
        ]);
        return Response.json({
          data: {
            records: {
              records: [
                {
                  id: RECORD_ID,
                  collectionId: "c-1",
                  version: 3,
                  data: {
                    title: `<img src=x onerror="alert(1)">`,
                    meta: { owner: `Bob & <Team>` },
                  },
                  createdBy: "u1",
                  createdAt: "2026-12-19T00:00:00Z",
                  updatedBy: "u1",
                  updatedAt: "2026-12-19T01:00:00Z",
                },
              ],
              total: 1,
              limit: 25,
              offset: 0,
            },
          },
        });
      },
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const req = new Request(
      `http://app.local/view?node=evil-node&collection=secrets&settings=${encodeURIComponent(
        JSON.stringify({ view: "form", collection: "secrets" }),
      )}`,
      { headers: { "x-aidash-viewer-token": secretToken } },
    );
    const res = await handler(req);
    const html = await res.text();
    assertEquals(res.status, 200);
    assertEquals(res.headers.get("x-aidash-viewer-token"), null);
    assert(!html.includes(secretToken), "viewer token leaked into HTML");
    assert(html.includes("&lt;img src=x onerror=&quot;alert(1)&quot;&gt;"));
    assert(!html.includes(`<img src=x onerror="alert(1)">`));
    assert(html.includes("Bob &amp; &lt;Team&gt;"));
    assert(
      mock.calls.every(
        (c) =>
          c.authorization === `Bearer ${secretToken}` &&
          c.viewerTokenHeader === null,
      ),
      "expected outbound /api/app calls to use Authorization: Bearer only",
    );
  },
);

Deno.test(
  "drawer edit posts RFC 7396 Merge Patch with expectedVersion",
  async () => {
    let capturedVars: Record<string, unknown> | null = null;
    const mock = makeMockFetch(
      {
        node: "node-a",
        settings: {
          view: "table",
          collection: "items",
          fields: [
            { field: "meta.owner", value_type: "text" },
            { field: "count", value_type: "integer" },
          ],
        },
      },
      (query, variables) => {
        assert(query.includes("updateRecord"));
        capturedVars = variables;
        return Response.json({
          data: {
            updateRecord: {
              record: {
                id: RECORD_ID,
                collectionId: "c-1",
                version: 5,
                data: {
                  meta: { owner: "alice", future_v2: "kept" },
                  count: 42,
                },
                createdBy: "u1",
                createdAt: "2026-12-19T00:00:00Z",
                updatedBy: "u2",
                updatedAt: "2026-12-19T02:00:00Z",
              },
              version: 5,
              changedFields: ["meta.owner", "count"],
            },
          },
        });
      },
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const form = new FormData();
    form.set("expected_version", "4");
    form.set("f_present:meta.owner", "1");
    form.set("f:meta.owner", "alice");
    form.set("f_present:count", "1");
    form.set("f:count", "42");
    const res = await handler(
      new Request(`http://app.local/records/${RECORD_ID}`, {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-1" },
        body: form,
      }),
    );
    const html = await res.text();
    assertEquals(res.status, 200);
    assertEquals(capturedVars, {
      node: "node-a",
      collectionName: "items",
      id: RECORD_ID,
      expectedVersion: 4,
      patch: { meta: { owner: "alice" }, count: 42 },
    });
    assert(html.includes("future_v2"));
    assertEquals(res.headers.get("hx-trigger"), "cv-refresh");
  },
);

Deno.test(
  "board move returns 409 conflict banner on VERSION_CONFLICT",
  async () => {
    const mock = makeMockFetch(
      {
        node: "node-a",
        settings: {
          view: "board",
          collection: "tasks",
          board: {
            column_field: "status",
            columns: ["todo", "doing", "done"],
          },
        },
      },
      () =>
        Response.json({
          errors: [
            {
              message: "expected version 2, current is 3",
              extensions: { code: "VERSION_CONFLICT" },
            },
          ],
        }),
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const body = new URLSearchParams({ expected_version: "2", column: "done" });
    const res = await handler(
      new Request(`http://app.local/records/${RECORD_ID}/move`, {
        method: "POST",
        headers: {
          "x-aidash-viewer-token": "vt-1",
          "content-type": "application/x-www-form-urlencoded",
          "hx-target": "board-error",
        },
        body,
      }),
    );
    const html = await res.text();
    assertEquals(res.status, 409);
    assertEquals(res.headers.get("hx-retarget"), null);
    assert(html.includes('data-conflict="true"'));
    assert(html.includes("Version conflict"));
    assert(html.includes('hx-get="/view"'));
  },
);

Deno.test(
  "board move rule violation renders alert without replacing board",
  async () => {
    const mock = makeMockFetch(
      {
        node: "node-a",
        settings: {
          view: "board",
          collection: "tasks",
          board: {
            column_field: "status",
            columns: ["todo", "doing", "done"],
          },
        },
      },
      () =>
        Response.json({
          errors: [
            {
              message: "status transition is not allowed",
              extensions: { code: "RULE_VIOLATION" },
            },
          ],
        }),
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const body = new URLSearchParams({ expected_version: "2", column: "done" });
    const res = await handler(
      new Request(`http://app.local/records/${RECORD_ID}/move`, {
        method: "POST",
        headers: {
          "x-aidash-viewer-token": "vt-1",
          "content-type": "application/x-www-form-urlencoded",
          "hx-target": "board-error",
        },
        body,
      }),
    );
    const html = await res.text();
    assertEquals(res.status, 422);
    assertEquals(res.headers.get("hx-retarget"), null);
    assert(html.includes('role="alert"'));
    assert(html.includes("status transition is not allowed"));
  },
);

Deno.test("form submit calls insertRecord with coerced types", async () => {
  let capturedVars: Record<string, unknown> | null = null;
  const mock = makeMockFetch(
    {
      node: "node-a",
      settings: {
        view: "form",
        collection: "experiments",
        form: {
          fields: [
            { field: "name", value_type: "text", required: true },
            { field: "score", value_type: "number" },
            { field: "passed", value_type: "boolean", input_type: "checkbox" },
          ],
        },
      },
    },
    (_query, variables) => {
      capturedVars = variables;
      return Response.json({
        data: {
          insertRecord: {
            record: {
              id: RECORD_ID,
              collectionId: "c-1",
              version: 1,
              data: variables.data,
              createdBy: "u1",
              createdAt: "2026-12-19T00:00:00Z",
              updatedBy: "u1",
              updatedAt: "2026-12-19T00:00:00Z",
            },
            version: 1,
            changedFields: ["name", "passed", "score"],
          },
        },
      });
    },
  );
  const handler = createHandler({
    apiUrl: "http://api.aidash.internal/",
    fetch: mock.fetch,
  });
  const form = new FormData();
  form.set("f:name", "Run #1");
  form.set("f:score", "98.5");
  form.set("f:passed", "true");
  const res = await handler(
    new Request("http://app.local/records", {
      method: "POST",
      headers: { "x-aidash-viewer-token": "vt-1" },
      body: form,
    }),
  );
  const html = await res.text();
  assertEquals(res.status, 200);
  assertEquals(capturedVars, {
    node: "node-a",
    collectionName: "experiments",
    data: { name: "Run #1", score: 98.5, passed: true },
  });
  assert(html.includes(`Created record ${RECORD_ID}`));
});

Deno.test(
  "aggregate bars view displays non-zero skipped count explicitly",
  async () => {
    const mock = makeMockFetch(
      {
        node: "node-a",
        settings: {
          view: "aggregate",
          collection: "ci-runs",
          aggregate: {
            group_by: [{ field: "branch", value_type: "text" }],
            aggregates: [
              { name: "runs", op: "count" },
              {
                name: "avg_ms",
                op: "avg",
                field: "duration_ms",
                value_type: "number",
              },
            ],
            display: "bars",
          },
        },
      },
      (query, variables) => {
        assert(query.includes("aggregateRecords"));
        assertEquals(variables.aggregates, [
          { name: "runs", op: "COUNT" },
          {
            name: "avg_ms",
            op: "AVG",
            field: "duration_ms",
            valueType: "NUMBER",
          },
        ]);
        return Response.json({
          data: {
            aggregateRecords: [
              {
                groups: { branch: "main" },
                totalCount: 10,
                values: { runs: 10, avg_ms: 120.5 },
                skipped: { runs: 0, avg_ms: 2 },
              },
            ],
          },
        });
      },
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const res = await handler(
      new Request("http://app.local/view", {
        headers: { "x-aidash-viewer-token": "vt-1" },
      }),
    );
    const html = await res.text();
    assertEquals(res.status, 200);
    assert(html.includes("cv-bar-fill"));
    assert(html.includes("2 skipped"));
    assert(!html.includes("0 skipped"));
  },
);

const VIEWER = { "x-aidash-viewer-token": "vt-1" };

Deno.test(
  "opening the app shows the whole document, htmx only a view",
  async () => {
    const mock = makeMockFetch(
      { node: "node-a", settings: { view: "table", collection: "tasks" } },
      () =>
        Response.json({
          data: { records: { records: [], total: 0, limit: 25, offset: 0 } },
        }),
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const open = async (path: string, headers: Record<string, string>) =>
      await (
        await handler(
          new Request(`http://app.local${path}`, {
            headers: { ...VIEWER, ...headers },
          }),
        )
      ).text();
    const page = { accept: "text/html,application/xhtml+xml" };

    const landing = await open("/", page);
    assert(landing.includes("<!doctype html>"));
    assert(landing.includes('id="drawer"'));
    assert(landing.includes("htmx.min.js"));
    assertEquals(mock.calls.length, 0, "the document reads no data");

    const second = await open("/view?offset=50", page);
    assert(second.includes('data-offset="50"'));

    const part = await open("/view", { "hx-request": "true", accept: "*/*" });
    assert(!part.includes("<!doctype html>"));
    assert(part.includes("cv-root"));
  },
);

/** The fields a browser submits for the form in `html`, unedited. */
function submittedFields(html: string): FormData {
  const text = (raw: string) =>
    raw
      .replaceAll("&lt;", "<")
      .replaceAll("&gt;", ">")
      .replaceAll("&quot;", '"')
      .replaceAll("&#39;", "'")
      .replaceAll("&amp;", "&");
  const form = new FormData();
  for (const [tag] of html.matchAll(/<input\b[^>]*>/g)) {
    const attribute = (name: string) =>
      new RegExp(`\\b${name}="([^"]*)"`).exec(tag)?.[1];
    const name = attribute("name");
    if (!name) continue;
    if (attribute("type") === "checkbox" && !/\schecked\b/.test(tag)) continue;
    form.append(text(name), text(attribute("value") ?? ""));
  }
  for (const [, name, value] of html.matchAll(
    /<textarea\b[^>]*\bname="(f:[^"]*)"[^>]*>\n?([^<]*)<\/textarea>/g,
  )) {
    form.append(text(name), text(value).replaceAll("\n", "\r\n"));
  }
  return form;
}

Deno.test(
  "saving a record sends only what was edited, in its own type",
  async () => {
    const data = {
      title: "Before",
      count: 7,
      enabled: true,
      empty: "",
      missing: null,
      due: "2026-12-24T10:00:00Z",
      notes: "one\ntwo",
    };
    const patches: unknown[] = [];
    const record = {
      id: RECORD_ID,
      collectionId: "c-1",
      version: 1,
      data,
      createdBy: "u1",
      createdAt: "2026-12-19T00:00:00Z",
      updatedBy: "u1",
      updatedAt: "2026-12-19T01:00:00Z",
    };
    const mock = makeMockFetch(
      // No field settings: every field and its type come from the Record.
      { node: "node-a", settings: { view: "table", collection: "tasks" } },
      (query, variables) => {
        if (!query.includes("updateRecord")) {
          return Response.json({ data: { record } });
        }
        patches.push(variables.patch);
        return Response.json({
          data: {
            updateRecord: { record: { ...record, version: 2 }, version: 2 },
          },
        });
      },
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const url = `http://app.local/records/${RECORD_ID}`;
    const drawer = await (
      await handler(new Request(url, { headers: VIEWER }))
    ).text();
    const save = async (edit: (form: FormData) => void) => {
      const form = submittedFields(drawer);
      edit(form);
      return await handler(
        new Request(url, { method: "POST", headers: VIEWER, body: form }),
      );
    };

    await save((form) => form.set("f:title", "After"));
    await save((form) => {
      form.set("f:count", "2.5");
      form.delete("f:enabled");
    });
    assertEquals(patches, [{ title: "After" }, { count: 2.5, enabled: false }]);

    const unchanged = await save(() => {});
    assertEquals(unchanged.status, 200);
    assert((await unchanged.text()).includes("Nothing was changed."));
    assertEquals(patches.length, 2);
  },
);

/** Runs `static/board.js` over a stand-in document and returns its handlers. */
async function boardHandlers(main: unknown, form: unknown = null) {
  const script = await Deno.readTextFile(
    new URL("../static/board.js", import.meta.url),
  );
  type BoardHandler = (event: unknown) => void;
  const handlers: Record<string, BoardHandler> = {};
  class Form {
    constructor(private inputs: unknown[]) {}
    querySelectorAll = () => this.inputs;
  }
  new Function("document", "HTMLFormElement", script)(
    {
      addEventListener: (name: string, run: BoardHandler) =>
        (handlers[name] = run),
      getElementById: () => main,
      querySelector: () => form,
    },
    Form,
  );
  return { handlers, Form };
}

Deno.test("a refresh asks for the page that is shown", async () => {
  const at = (offset: string) => ({
    dataset: { offset: "0" },
    querySelector: () => ({ dataset: { offset } }),
  });
  for (const [shown, asked, path] of [
    ["50", "/view", "/view?offset=50"],
    ["0", "/view", "/view"],
    ["50", "/view?offset=0", "/view?offset=0"],
  ]) {
    const { handlers } = await boardHandlers(at(shown));
    const detail = { path: asked, elt: {}, parameters: {} };
    handlers["htmx:configRequest"]({ detail });
    assertEquals(detail.path, path);
  }
});

Deno.test("a live change does not clear a form being filled in", async () => {
  for (const [form, type, stopped] of [
    [{}, "aidash:data_change", true],
    [null, "aidash:data_change", false],
    [{}, "click", false],
  ] as const) {
    const { handlers } = await boardHandlers(null, form);
    let prevented = false;
    handlers["htmx:configRequest"]({
      preventDefault: () => (prevented = true),
      detail: { path: "/view", elt: {}, triggeringEvent: { type } },
    });
    assertEquals(prevented, stopped);
  }
});

Deno.test(
  "a picked time is sent as an instant, an unedited one as shown",
  async () => {
    const { handlers, Form } = await boardHandlers(null);
    const local = "2026-12-24T13:45";
    const parameters: Record<string, string> = {
      "f:due": local,
      "f:kept": local,
      "o:kept": local,
      "f:empty": "",
    };
    const inputs = ["due", "kept", "empty"].map((name) => ({
      name: `f:${name}`,
      value: parameters[`f:${name}`],
    }));
    handlers["htmx:configRequest"]({
      detail: { path: "/records", elt: new Form(inputs), parameters },
    });
    assertEquals(parameters["f:due"], new Date(local).toISOString());
    assertEquals(parameters["f:kept"], local);
    assertEquals(parameters["f:empty"], "");
    assertEquals(
      coerceFieldValue(parameters["f:due"], "datetime"),
      parameters["f:due"],
    );
    let refused = "";
    try {
      coerceFieldValue(local, "datetime");
    } catch (error) {
      refused = String(error);
    }
    assert(refused.includes("time zone"));
  },
);

Deno.test(
  "a board shows every page and moves to any column it shows",
  async () => {
    const all = Array.from({ length: 26 }, (_, index) => ({
      id: `00000000-0000-4000-8000-${String(index).padStart(12, "0")}`,
      version: 1,
      data: {
        title: `card-${index}`,
        status: index === 25 ? "blocked" : "todo",
      },
    }));
    let total = all.length;
    const patches: unknown[] = [];
    const mock = makeMockFetch(
      {
        node: "node-a",
        settings: {
          view: "board",
          collection: "tasks",
          board: {
            column_field: "status",
            columns: ["todo", "done"],
            allow_unknown_column: true,
          },
        },
      },
      (query, variables) => {
        if (query.includes("updateRecord")) {
          patches.push(variables.patch);
          return Response.json({ data: { updateRecord: { version: 2 } } });
        }
        const offset = variables.offset as number;
        const limit = variables.limit as number;
        return Response.json({
          data: {
            records: {
              records: all.slice(0, total).slice(offset, offset + limit),
              total,
              limit,
              offset,
            },
          },
        });
      },
    );
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mock.fetch,
    });
    const ask = async (path: string, body?: FormData) => {
      const response = await handler(
        new Request(`http://app.local${path}`, {
          method: body ? "POST" : "GET",
          headers: VIEWER,
          body,
        }),
      );
      return {
        status: response.status,
        html: await response.text(),
        retarget: response.headers.get("hx-retarget"),
        reswap: response.headers.get("hx-reswap"),
      };
    };

    const first = await ask("/view");
    assert(first.html.includes('hx-get="/view?offset=25"'));
    assert(!first.html.includes("card-25"));
    const second = await ask("/view?offset=25");
    assert(second.html.includes("card-25"));
    assert(second.html.includes('data-offset="25"'));
    assert(second.html.includes('id="board-error"'));
    const action = `/records/${all[25].id}/move?offset=25`;
    assert(second.html.includes(`hx-post="${action}"`));
    assert(second.html.includes('hx-target="#board-error"'));

    const move = new FormData();
    move.set("expected_version", "1");
    move.set("column", "blocked");
    const moved = await ask(action, move);
    assertEquals(moved.status, 200);
    assertEquals(moved.retarget, "#app-content");
    assertEquals(moved.reswap, "innerHTML");
    assertEquals(patches, [{ status: "blocked" }]);
    assert(moved.html.includes("card-25"), "the viewer stays on the page");

    // The page emptied: the last one that has records is shown.
    total = 25;
    const back = await ask("/view?offset=25");
    assert(back.html.includes("card-24"));
    assert(back.html.includes('data-offset="0"'));
  },
);

Deno.test("a text that begins with a line break is shown whole", async () => {
  const notes = "\nfirst\nsecond";
  const mock = makeMockFetch(
    { node: "node-a", settings: { view: "table", collection: "tasks" } },
    () =>
      Response.json({
        data: {
          record: {
            id: RECORD_ID,
            collectionId: "c-1",
            version: 1,
            data: { notes },
            createdBy: "u1",
            createdAt: "2026-12-19T00:00:00Z",
            updatedBy: "u1",
            updatedAt: "2026-12-19T00:00:00Z",
          },
        },
      }),
  );
  const handler = createHandler({
    apiUrl: "http://api.aidash.internal/",
    fetch: mock.fetch,
  });
  const drawer = await (
    await handler(
      new Request(`http://app.local/records/${RECORD_ID}`, { headers: VIEWER }),
    )
  ).text();
  const area = /<textarea[^>]*name="f:notes"[^>]*>([^]*?)<\/textarea/.exec(
    drawer,
  );
  // The browser drops the first line break of the two.
  assertEquals(area?.[1], `\n${notes}`);
});

Deno.test(
  "literal __empty__ column value is distinct from unassigned empty column",
  () => {
    assertEquals(columnKeyFromValue(null), "");
    assertEquals(columnKeyFromValue(undefined), "");
    assertEquals(columnKeyFromValue(""), "");
    assertEquals(columnLabelFromKey(""), "Unassigned");
    assertEquals(columnKeyFromValue("__empty__"), "__empty__");
    assertEquals(columnLabelFromKey("__empty__"), "__empty__");

    assertEquals(
      extractMoveFromSubmission({
        json: { expected_version: 1, column: "__empty__" },
      }),
      { expectedVersion: 1, column: "__empty__" },
    );
    assertEquals(
      extractMoveFromSubmission({
        json: { expected_version: 1, column: "" },
      }),
      { expectedVersion: 1, column: null },
    );
  },
);
