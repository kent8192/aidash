import { createHandler } from "../server.ts";

function assert(
  condition: unknown,
  msg = "assertion failed",
): asserts condition {
  if (!condition) throw new Error(msg);
}

function assertEquals<T>(actual: T, expected: T, msg = ""): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    throw new Error(`${msg ? `${msg}: ` : ""}expected ${e}, got ${a}`);
  }
}

function makeMockFetch() {
  const calls: string[] = [];
  const fetchFn: typeof globalThis.fetch = async (_input, init) => {
    const body = JSON.parse(String(init?.body ?? "{}")) as {
      query: string;
      variables?: Record<string, unknown>;
    };
    if (body.query.includes("PlacementSettings")) {
      calls.push("PlacementSettings");
      return Response.json({
        data: {
          placementSettings: {
            placementId: "plc-1",
            node: "default-node",
            name: "Starter App",
            settings: { collection: "items", title: "Team Backlog" },
          },
        },
      });
    }
    if (body.query.includes("ViewerContext")) {
      calls.push("ViewerContext");
      return Response.json({
        data: {
          settings: {
            viewer: {
              subject: "alice",
              displayName: "Alice",
              timeZone: "Asia/Tokyo",
              locale: "en",
            },
            nodes: [
              { name: "default-node", label: "Default", isDefault: true },
            ],
          },
        },
      });
    }
    if (body.query.includes("ListRecords")) {
      calls.push("ListRecords");
      return Response.json({
        data: {
          records: {
            records: [
              {
                id: "rec-1",
                version: 1,
                data: {
                  title: "<b>Review PR</b>",
                  status: "in_progress",
                  notes: "Check XSS escaping",
                },
                createdBy: "alice",
                createdAt: "2026-12-16T00:00:00Z",
                updatedBy: "alice",
                updatedAt: "2026-12-16T01:00:00Z",
              },
            ],
            total: 1,
            limit: 200,
            offset: 0,
          },
        },
      });
    }
    if (body.query.includes("InsertRecord")) {
      calls.push("InsertRecord");
      const data = (body.variables?.data ?? {}) as Record<string, unknown>;
      return Response.json({
        data: {
          insertRecord: {
            record: {
              id: "rec-2",
              version: 1,
              data,
              createdBy: "alice",
              createdAt: "2026-12-16T02:00:00Z",
              updatedBy: "alice",
              updatedAt: "2026-12-16T02:00:00Z",
            },
          },
        },
      });
    }
    return Response.json({ data: {} });
  };
  return { fetchFn, calls };
}

Deno.test("GET / opens the document that loads the view", async () => {
  const { fetchFn, calls } = makeMockFetch();
  const handler = createHandler({
    apiUrl: "http://api.aidash.internal/",
    fetch: fetchFn,
  });
  const res = await handler(
    new Request("http://app.local/", {
      headers: { "x-aidash-viewer-token": "vt-1" },
    }),
  );
  assertEquals(res.status, 200);
  const page = await res.text();
  assert(page.startsWith("<!doctype html>"));
  assert(page.includes('hx-get="/view"'));
  assert(page.includes('id="drawer"'));
  assertEquals(calls, []);
});

Deno.test(
  "GET /view renders escaped HTMX fragment and GET /forms/item skips full list load",
  async () => {
    const { fetchFn, calls } = makeMockFetch();
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: fetchFn,
      now: () => new Date("2026-12-16T12:00:00Z"),
    });

    const viewRes = await handler(
      new Request("http://app.local/view", {
        headers: { "x-aidash-viewer-token": "vt-1" },
      }),
    );
    assertEquals(viewRes.status, 200);
    const viewHtml = await viewRes.text();
    assert(viewHtml.includes("Team Backlog"));
    assert(viewHtml.includes("&lt;b&gt;Review PR&lt;/b&gt;"));
    assert(!viewHtml.includes("<b>Review PR</b>"));

    // Drawer form route loads ONLY PlacementSettings (never ListRecords)
    calls.length = 0;
    const formRes = await handler(
      new Request("http://app.local/forms/item", {
        headers: { "x-aidash-viewer-token": "vt-1" },
      }),
    );
    assertEquals(formRes.status, 200);
    assertEquals(calls, ["PlacementSettings"]);
    const formHtml = await formRes.text();
    assert(formHtml.includes('hx-post="/items"'));
    // A refusal shows in the open form, not behind it.
    assert(formHtml.includes('hx-target="#drawer-error"'));
  },
);

Deno.test(
  "POST /items validates form, returns partial card, closes the drawer + HX-Trigger",
  async () => {
    const { fetchFn } = makeMockFetch();
    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: fetchFn,
    });

    const invalid = new FormData();
    invalid.set("title", "   ");
    const badRes = await handler(
      new Request("http://app.local/items", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-1" },
        body: invalid,
      }),
    );
    assertEquals(badRes.status, 422);

    const valid = new FormData();
    valid.set("title", "New <i>task</i>");
    valid.set("status", "open");
    valid.set("notes", "Ship it");
    const okRes = await handler(
      new Request("http://app.local/items", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-1" },
        body: valid,
      }),
    );
    assertEquals(okRes.status, 201);
    assertEquals(okRes.headers.get("hx-trigger"), "aidash:close, app-refresh");
    assertEquals(okRes.headers.get("hx-retarget"), "#items-list");
    const okHtml = await okRes.text();
    assert(okHtml.includes("New &lt;i&gt;task&lt;/i&gt;"));
  },
);
