/**
 * Runs the shipped measurement tool as a Duty does, with its requester's token,
 * and reads the outcome on the shipped Reports page.
 */

import {
  createFakeTenant,
  type FakeAppApi,
  type FakeCaller,
  MEASURE_TOOL,
  viaReports,
} from "./support/fake_app_api.ts";
import {
  addDuty,
  addKgi,
  addKpi,
  addMeasurement,
  addTask,
  approve,
  approveAll,
  assert,
  assertEquals,
  assertIncludes,
  card,
  startRun,
  visit,
} from "./support/harness.ts";

const TOOL = new URL("../tools/measure_throughput.py", import.meta.url)
  .pathname;
const SDK = new URL("../../../../runner/sdk/python", import.meta.url).pathname;
const MINUTE = 60_000;
/** The SDK's name for a batch of writes. */
const BATCH = "BatchWriteRecords";
const script = (subject: string): FakeCaller => ({
  subject,
  scriptToolVersion: MEASURE_TOOL,
});

/** The tool reads the real clock, so the Tenant lives now too. */
function tenant(): FakeAppApi {
  const api = createFakeTenant();
  api.now = new Date();
  approveAll(api);
  return api;
}

const ago = (api: FakeAppApi, minutes: number) =>
  new Date(api.now.getTime() - minutes * MINUTE).toISOString();

/** One KGI over its whole life, so no test depends on the day of the month. */
function kgiOf(api: FakeAppApi, subject: string, data: object = {}): string {
  return addKgi(
    api,
    "eng",
    { period: "cumulative", ...data },
    viaReports(subject),
    ago(api, 60 * 24 * 40),
  );
}

/** Runs the tool. Its outcome is the last Record it wrote, or that it wrote none. */
async function run(
  api: FakeAppApi,
  subject: string,
  input: { node: string; indicator_id: string; indicator_kind: "kgi" | "kpi" },
): Promise<{ code: number; result: Record<string, unknown> }> {
  // The measurement Duty runs in the Node of its indicator.
  const token = startRun(api, {
    ...script(subject),
    runNode: input.node,
  });
  const before = new Set(values(api, input.node).map((r) => r.id));
  const server = Deno.serve(
    { port: 0, hostname: "127.0.0.1", onListen: () => {} },
    (request) => api.fetch(request),
  );
  try {
    const child = new Deno.Command("python3", {
      args: ["-B", TOOL],
      env: {
        PYTHONPATH: SDK,
        AIDASH_API_URL: `http://127.0.0.1:${server.addr.port}/`,
        AIDASH_APP_TOKEN: token,
        no_proxy: "127.0.0.1",
      },
      stdin: "piped",
      stdout: "piped",
      stderr: "piped",
    }).spawn();
    const writer = child.stdin.getWriter();
    await writer.write(new TextEncoder().encode(JSON.stringify(input)));
    await writer.close();
    const { code, stdout, stderr } = await child.output();
    const read = new TextDecoder();
    if (code !== 0) return { code, result: JSON.parse(read.decode(stderr)) };
    // Nobody approved its caller as a destination.
    assertEquals(read.decode(stdout), "[]\n");
    const written = values(api, input.node).filter((r) => !before.has(r.id));
    return { code, result: written.at(-1) ?? { status: "skipped" } };
  } finally {
    await server.shutdown();
  }
}

const values = (api: FakeAppApi, node = "eng") =>
  api.live(node, "measurement").filter((r) => r.recordKind === undefined);

Deno.test(
  "a KGI's setter measures it, and the page counts the value",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob");
    addTask(api, "1", "eng", { endedAt: ago(api, 60) });
    addTask(api, "2", "eng", { endedAt: ago(api, 90) });
    addTask(api, "3", "eng");
    addTask(api, "4", "default", { endedAt: ago(api, 60) });
    const input = {
      node: "eng",
      indicator_id: kgi,
      indicator_kind: "kgi",
    } as const;
    const { code, result } = await run(api, "bob", input);
    assertEquals([code, result.status, result.value], [0, "ok", 2]);

    const [stored] = values(api);
    assertEquals(
      [stored.indicatorId, stored.value, stored.unit, stored.status],
      [kgi, 2, "tasks", "ok"],
    );
    assertEquals(
      api.latest(api.record(stored.id)).provenance.scriptToolVersion,
      MEASURE_TOOL,
    );
    api.now = new Date();
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(card(html, "kgi", kgi), "2 <small>tasks</small>");

    // Again within 15 minutes: nothing is counted twice.
    assertEquals((await run(api, "bob", input)).result.status, "skipped");
    assertEquals(values(api).length, 1);
  },
);

/** alice's KGI over the Tasks of the whole Tenant: 10, 20 and 30 of them. */
function tenantKgi(sizes: readonly number[] = [10, 20, 30]) {
  const api = tenant();
  api.nodes.push({ name: "ops", isDefault: false });
  api.members[0].nodeRoles.ops = "admin";
  api.flows = [];
  approveAll(api);
  const kgi = addKgi(
    api,
    "default",
    { scope: "tenant", period: "cumulative" },
    viaReports("alice"),
    ago(api, 60 * 24 * 40),
  );
  sizes.forEach((size, at) => {
    const node = api.nodes[at].name;
    for (let n = 0; n < size; n += 1) {
      addTask(api, `${node}-${n}`, node, { endedAt: ago(api, 60 + n) });
    }
  });
  const input = {
    node: "default",
    indicator_id: kgi,
    indicator_kind: "kgi",
  } as const;
  return { api, kgi, measure: () => run(api, "alice", input) };
}

const REMEDY = "the whole Tenant could not be read";

Deno.test("a Tenant KGI counts every Task of the Tenant once", async () => {
  const { api, measure } = tenantKgi();
  assertEquals((await measure()).result.value, 60);
  assertEquals((await measure()).result.status, "skipped");
  assertEquals(
    values(api, "default").map((r) => r.value),
    [60],
  );
});

Deno.test("a Tenant without a finished Task is measured as zero", async () => {
  const { result } = await tenantKgi([]).measure();
  assertEquals([result.status, result.value], ["ok", 0]);
});

Deno.test(
  "a Tenant KGI has no value while a part of the Tenant is out of reach",
  async () => {
    const cases: Array<
      [string, (api: FakeAppApi) => void, (api: FakeAppApi) => void]
    > = [
      [
        "a Thread is hidden",
        (api) => (api.tasks[7].hiddenFrom = ["alice"]),
        (api) => delete api.tasks[7].hiddenFrom,
      ],
      [
        "a Node is not approved",
        (api) => (api.flows = api.flows.filter((f) => f.source !== "ops")),
        (api) => approveAll(api),
      ],
      [
        "a Node is not readable",
        (api) => {
          api.members[0].isTenantAdministrator = false;
          delete api.members[0].nodeRoles.ops;
        },
        (api) => {
          api.members[0].isTenantAdministrator = true;
        },
      ],
      [
        "a Task has no completion time",
        (api) => (api.tasks[59].completedAt = null),
        (api) => (api.tasks[59].completedAt = ago(api, 45)),
      ],
    ];
    for (const [name, hide, show] of cases) {
      const { api, kgi, measure } = tenantKgi();
      addMeasurement(api, "default", kgi, 100, script("alice"), ago(api, 50), {
        sourceKind: "script_tool",
      });
      addTask(api, "new", "eng", { endedAt: ago(api, 45) });
      hide(api);
      const { result } = await measure();
      assertEquals([result.status, result.value ?? null], ["failed", null]);
      if (!name.includes("time")) {
        assertIncludes(String(result.error), REMEDY);
      }
      assert(!/\d/.test(String(result.error)), `${name}: ${result.error}`);
      api.now = new Date();
      const page = await visit(api, "alice").get("/view");
      assertIncludes(card(page.html, "kgi", kgi), "100 <small>tasks</small>");

      // The next run counts what finished since the last good value, once.
      show(api);
      for (const record of api.records) {
        if (record.id === result.id) record.createdAt = ago(api, 20);
      }
      const expected = name.includes("time") ? 2 : 1;
      assertEquals((await measure()).result.value, expected, name);
    }
  },
);

Deno.test("nothing is published that may not be", async () => {
  const cases: Array<[string, (api: FakeAppApi) => void]> = [
    [
      "a right was lost while the Tasks were read",
      (api) => (api.tasks[7].hiddenFrom = ["alice"]),
    ],
    [
      "the approval was withdrawn",
      (api) => (api.flows = api.flows.filter((f) => f.source !== "ops")),
    ],
  ];
  for (const [name, change] of cases) {
    const { api, measure } = tenantKgi();
    api.afterRequest = (request) => {
      if (request === "Reports_every_task") change(api);
    };
    assertEquals((await measure()).code, 1, name);
    assertEquals(values(api, "default"), [], name);
  }
});

Deno.test("a Node's KGI needs no approval and reads its own Node", async () => {
  const api = tenant();
  api.flows = [];
  const kgi = kgiOf(api, "alice");
  addTask(api, "1", "eng", { endedAt: ago(api, 60) });
  addTask(api, "2", "default", { endedAt: ago(api, 60) });
  assertEquals((await run(api, "alice", measured(kgi))).result.value, 1);
});

Deno.test(
  "each run counts only what finished since the last good one",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob");
    addMeasurement(api, "eng", kgi, 7, script("bob"), ago(api, 60), {
      sourceKind: "script_tool",
    });
    // A failure in between moves nothing.
    addMeasurement(api, "eng", kgi, null, script("bob"), ago(api, 30), {
      sourceKind: "script_tool",
      status: "failed",
      error: "down",
    });
    addTask(api, "old", "eng", { endedAt: ago(api, 90) });
    addTask(api, "new", "eng", { endedAt: ago(api, 45) });
    const { result } = await run(api, "bob", {
      node: "eng",
      indicator_id: kgi,
      indicator_kind: "kgi",
    });
    assertEquals([result.status, result.value], ["ok", 1]);
    api.now = new Date();
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(card(html, "kgi", kgi), "8 <small>tasks</small>");
  },
);

Deno.test("a number a person corrected still covers its period", async () => {
  const api = tenant();
  const kgi = kgiOf(api, "bob");
  const extra = { sourceKind: "script_tool" };
  const value = addMeasurement(
    api,
    "eng",
    kgi,
    7,
    script("bob"),
    ago(api, 60),
    extra,
  );
  api.update(value, { value: 6 }, viaReports("bob"), ago(api, 50));
  addTask(api, "old", "eng", { endedAt: ago(api, 90) });
  addTask(api, "new", "eng", { endedAt: ago(api, 45) });
  const { result } = await run(api, "bob", {
    node: "eng",
    indicator_id: kgi,
    indicator_kind: "kgi",
  });
  assertEquals([result.status, result.value], ["ok", 1]);
  api.now = new Date();
  const { html } = await visit(api, "bob").get("/view");
  assertIncludes(card(html, "kgi", kgi), "7 <small>tasks</small>");
});

Deno.test(
  "another tool's value, or a time still to come, does not move the start",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob");
    const extra = { sourceKind: "script_tool" };
    const other = { subject: "dave", scriptToolVersion: "acme.sales@2.0.0" };
    addMeasurement(api, "eng", kgi, 1, other, ago(api, 5), extra);
    addMeasurement(api, "eng", kgi, 1, script("bob"), ago(api, 60), {
      ...extra,
      measuredAt: ago(api, -60),
    });
    addTask(api, "1", "eng", { endedAt: ago(api, 30) });
    const { result } = await run(api, "bob", {
      node: "eng",
      indicator_id: kgi,
      indicator_kind: "kgi",
    });
    assertEquals([result.status, result.value], ["ok", 1]);
  },
);

Deno.test(
  "a KPI counts its Duty's Tasks, for that Duty's requester",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob");
    addDuty(api, "d-eng", "eng", "dave");
    const kpi = addKpi(
      api,
      "eng",
      { kgiId: kgi, dutyId: "d-eng", period: "cumulative" },
      viaReports("dave"),
      ago(api, 60 * 24 * 40),
    );
    addTask(api, "1", "eng", { startedByDuty: "d-eng", endedAt: ago(api, 60) });
    addTask(api, "2", "eng", { endedAt: ago(api, 60) });
    // The Duty's own Router and this measurement run as Tasks, too.
    addTask(api, "3", "eng", {
      startedByDuty: "d-eng",
      runsScript: true,
      endedAt: ago(api, 60),
    });
    const input = {
      node: "eng",
      indicator_id: kpi,
      indicator_kind: "kpi",
    } as const;
    const refused = await run(api, "bob", input);
    assertEquals(refused.code, 1);
    assertIncludes(String(refused.result.error), "requester of the KPI's Duty");
    assertEquals((await run(api, "dave", input)).result.value, 1);
  },
);

Deno.test(
  "others' KGIs, ended KGIs and another Node's are refused without a Record",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob");
    const ended = kgiOf(api, "bob");
    const elsewhere = kgiOf(api, "bob", {
      scriptToolVersion: "acme.sales@2.0.0",
    });
    api.update(ended, { status: "ended" }, viaReports("bob"));
    // Written back outside Reports; the end still stands.
    api.update(ended, { status: "active" }, { subject: "bob" });
    const attempts = [
      ["alice", "eng", kgi, "Only the KGI's setter"],
      ["bob", "eng", ended, "has ended"],
      ["bob", "eng", elsewhere, "is not measured by"],
      ["bob", "default", kgi, ""],
    ] as const;
    await Promise.all(
      attempts.map(async ([subject, node, indicator_id, reason]) => {
        const { code, result } = await run(api, subject, {
          node,
          indicator_id,
          indicator_kind: "kgi",
        });
        assertEquals(code, 1);
        assertIncludes(String(result.error), reason);
      }),
    );
    assertEquals([...values(api), ...values(api, "default")], []);
  },
);

const measured = (kgi: string) =>
  ({ node: "eng", indicator_id: kgi, indicator_kind: "kgi" }) as const;

/** Two measurements of which neither writes a value before both have read. */
async function atOnce(api: FakeAppApi, kgi: string) {
  const batches: Array<() => void> = [];
  api.beforeRequest = async (name) => {
    // The first batch may only make the Record that both go by.
    if (name !== BATCH || !isTurnMade(api)) return;
    if (batches.length >= 2) return;
    await new Promise<void>((resolve) => {
      batches.push(resolve);
      if (batches.length === 2) for (const go of batches) go();
    });
  };
  const runs = await Promise.all([
    run(api, "bob", measured(kgi)),
    run(api, "bob", measured(kgi)),
  ]);
  api.beforeRequest = null;
  return runs;
}

const isTurnMade = (api: FakeAppApi) =>
  api
    .live("eng", "measurement")
    .some((r) => r.recordKind === "aidash.reports.measuring");

Deno.test("a measurement whose answer was lost is not made twice", async () => {
  const api = tenant();
  const kgi = kgiOf(api, "bob");
  addTask(api, "1", "eng", { endedAt: ago(api, 60) });
  api.afterRequest = (name) => {
    if (name === BATCH && values(api).length > 0) {
      throw new Error("the answer was lost");
    }
  };
  assertEquals((await run(api, "bob", measured(kgi))).code, 1);
  api.afterRequest = null;
  assertEquals((await run(api, "bob", measured(kgi))).result.status, "skipped");
  assertEquals(values(api).length, 1);
});

Deno.test(
  "two measurements at once write one value, however often it was deleted",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob");
    addTask(api, "1", "eng", { endedAt: ago(api, 60) });
    for (let time = 0; time < 5; time += 1) {
      const runs = await atOnce(api, kgi);
      assertEquals(
        runs.map(({ code }) => code),
        [0, 0],
        `time ${time}`,
      );
      assertEquals(
        values(api).map((r) => r.value),
        [1],
      );
      api.remove(values(api)[0].id, viaReports("bob"));
      // Nor does it matter that somebody deletes the Record both go by.
      if (time === 2) {
        const [turn] = api
          .live("eng", "measurement")
          .filter((r) => r.recordKind === "aidash.reports.measuring");
        api.remove(turn.id, viaReports("bob"));
      }
    }
    // The page does not take that Record for a broken measurement.
    api.now = new Date();
    const { html } = await visit(api, "bob").get("/view");
    assert(!html.includes("aidash.reports.measuring"));
  },
);

Deno.test(
  "a completed Task without a time fails the measurement instead of lowering it",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob");
    addMeasurement(api, "eng", kgi, 4, script("bob"), ago(api, 120));
    addTask(api, "1", "eng", { endedAt: ago(api, 60) });
    addTask(api, "2", "eng", { status: "COMPLETED" });
    const input = measured(kgi);
    const { result } = await run(api, "bob", input);
    assertEquals([result.status, result.value ?? null], ["failed", null]);
    assertIncludes(String(result.error), "some completed Tasks have no");
    api.now = new Date();
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(card(html, "kgi", kgi), "4 <small>tasks</small>");

    // Once the time is known, both count, and only once.
    const failed = values(api).find((r) => r.status === "failed");
    assert(failed);
    api.record(failed.id).createdAt = ago(api, 20);
    api.tasks.find((t) => t.id === "2")!.completedAt = ago(api, 30);
    assertEquals((await run(api, "bob", input)).result.value, 2);
  },
);

Deno.test("a deleted measurement can be made again", async () => {
  const api = tenant();
  const kgi = kgiOf(api, "bob");
  addTask(api, "1", "eng", { endedAt: ago(api, 60) });
  // Nobody can use up the IDs a measurement may take.
  for (let time = 0; time < 6; time += 1) {
    const { result } = await run(api, "bob", measured(kgi));
    assertEquals([result.status, result.value], ["ok", 1]);
    api.remove(values(api)[0].id, viaReports("bob"));
  }
});

Deno.test(
  "what finished before the deadline counts though it is measured after",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob", { deadline: ago(api, 60) });
    addTask(api, "in time", "eng", { endedAt: ago(api, 90) });
    addTask(api, "late", "eng", { endedAt: ago(api, 30) });
    const { result } = await run(api, "bob", measured(kgi));
    assertEquals([result.status, result.value], ["ok", 1]);
    api.now = new Date();
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(card(html, "kgi", kgi), "1 <small>tasks</small>");

    // Nothing is left to measure after the deadline.
    const [stored] = values(api);
    api.record(stored.id).createdAt = ago(api, 20);
    assertEquals(
      (await run(api, "bob", measured(kgi))).result.status,
      "skipped",
    );
    assertEquals(values(api).length, 1);
  },
);

Deno.test("a successor may measure only once the setter has left", async () => {
  const api = tenant();
  const kgi = kgiOf(api, "bob", { successorId: "alice" });
  const input = {
    node: "eng",
    indicator_id: kgi,
    indicator_kind: "kgi",
  } as const;
  assertEquals((await run(api, "alice", input)).code, 1);
  const bob = api.members.find((m) => m.subject === "bob");
  assert(bob);
  bob.nodeRoles = {};
  assertEquals((await run(api, "alice", input)).result.status, "ok");
});

Deno.test(
  "a measurement that cannot be made is stored as failed and shown",
  async () => {
    const api = tenant();
    const kgi = kgiOf(api, "bob", { aggregation: "count" });
    const { code, result } = await run(api, "bob", {
      node: "eng",
      indicator_id: kgi,
      indicator_kind: "kgi",
    });
    assertEquals(
      [code, result.status, result.value ?? null],
      [0, "failed", null],
    );
    assertEquals(
      values(api).map((r) => r.status),
      ["failed"],
    );
    api.now = new Date();
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(card(html, "kgi", kgi), "counts measurements, not Tasks");
  },
);

Deno.test("only Reports' own Collection is written or expired", async () => {
  const api = tenant();
  const kgi = kgiOf(api, "bob", { aggregation: "latest" });
  const year = 60 * 24 * 365;
  const old = addMeasurement(
    api,
    "eng",
    kgi,
    1,
    script("bob"),
    ago(api, 2 * year),
  );
  const input = {
    node: "eng",
    indicator_id: kgi,
    indicator_kind: "kgi",
  } as const;
  assertEquals((await run(api, "bob", input)).code, 0);
  assertEquals(api.latest(api.record(old)).changeKind, "DELETED");

  // The same name without the marker is somebody else's Collection.
  const foreign = tenant();
  const own = kgiOf(foreign, "bob");
  for (const marker of foreign
    .live("eng", "measurement")
    .filter((r) => r.recordKind === "aidash.reports.collection")) {
    foreign.remove(marker.id, viaReports("bob"));
  }
  const theirs = addMeasurement(
    foreign,
    "eng",
    own,
    1,
    script("bob"),
    ago(foreign, 2 * year),
  );
  const refused = await run(foreign, "bob", { ...input, indicator_id: own });
  assertEquals(refused.code, 1);
  assertIncludes(String(refused.result.error), "not Reports' own");
  assertEquals(foreign.record(theirs).versions.length, 1);
});
