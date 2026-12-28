/**
 * Drives the shipped Reports handler against an in-memory App API that parses
 * its real queries (`support/fake_app_api.ts`).
 */

import { builtinVersionId } from "./support/builtin_version.ts";
import { REPORTS_APP_VERSION_IDS } from "../domain/history.ts";
import {
  buildReport,
  DEFAULT_PLACEMENT_SETTINGS,
  REPORT_SECTION_ORDER,
} from "../domain/logic.ts";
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
  appApi,
  assert,
  assertEquals,
  assertIncludes,
  card,
  KGI,
  openRequests,
  section,
  visit,
} from "./support/harness.ts";
import { loadReport } from "../api/report.ts";

const script = (subject: string): FakeCaller => ({
  subject,
  scriptToolVersion: MEASURE_TOOL,
});
const model = (subject: string): FakeCaller => ({ subject, runId: "run-llm" });
const direct = (subject: string): FakeCaller => ({ subject });

const NEW_KGI = {
  scope: "node",
  node: "eng",
  name: "Shipped",
  unit: "prs",
  direction: "higher_is_better",
  target: 100,
  period: "month",
  aggregation: "sum",
  measurement_method: "certified_script",
};

// --- The page ---

Deno.test(
  "the page shows the nine sections in order, two of which never fold",
  async () => {
    const api = createFakeTenant();
    addKgi(api, "default", { scope: "tenant", name: "Shipped <b>PRs</b>" });
    const { status, html } = await visit(api, "alice").get("/view");
    assertEquals(status, 200);
    assertEquals(
      [...html.matchAll(/data-section-id="(\w+)"/g)].map((m) => m[1]),
      [...REPORT_SECTION_ORDER],
    );
    assertEquals(
      [...html.matchAll(/<section [^>]*data-section-id="(\w+)"/g)].map(
        (m) => m[1],
      ),
      ["pending_decisions", "kgis"],
    );
    assertIncludes(
      html,
      `<details class="rp-section" data-section-id="uncertified_kpis">`,
    );
    assertIncludes(html, "Shipped &lt;b&gt;PRs&lt;/b&gt;");
    assert(!html.includes("<b>PRs</b>"));
  },
);

Deno.test(
  "a request without a viewer token is refused, and no token leaks into an error",
  async () => {
    const api = createFakeTenant();
    const { createHandler } = await import("../server.ts");
    const bare = await createHandler({ fetch: api.fetch })(
      new Request("https://reports.test/view"),
    );
    assertEquals(bare.status, 401);
    assertEquals(api.requests.length, 0);

    const failing = createHandler({
      fetch: () => Promise.reject(new Error("no route for viewer-alice")),
    });
    const reply = await failing(
      new Request("https://reports.test/view", {
        headers: { "x-aidash-viewer-token": "viewer-alice" },
      }),
    );
    assertEquals(reply.status, 502);
    assert(!(await reply.text()).includes("viewer-alice"));
  },
);

Deno.test(
  "the app knows its own writes by the version id Aidash derives for it",
  async () => {
    const manifest = JSON.parse(
      await Deno.readTextFile(new URL("../app.json", import.meta.url)),
    );
    const id = await builtinVersionId(manifest.id, manifest.version);
    assert(REPORTS_APP_VERSION_IDS.has(id), `add ${id} for this release`);
  },
);

// --- F1: which Collections are Reports' own ---

Deno.test(
  "an unrelated Collection of the same name is never read, changed or expired",
  async () => {
    const api = createFakeTenant({ setUp: false });
    const theirs = api.addCollection("eng", "measurement", 30);
    const kgi = "their-indicator";
    addMeasurement(
      api,
      "eng",
      kgi,
      7,
      direct("dave"),
      "2020-01-01T00:00:00.000Z",
    );
    // Someone claims it by hand, but not through Reports.
    api.insert(
      "eng",
      "measurement",
      {
        recordKind: "aidash.reports.collection",
        collectionKind: "measurement",
        collectionId: theirs.id,
      },
      direct("dave"),
    );
    const before = structuredClone(
      api.records.filter((r) => r.collectionId === theirs.id),
    );

    const alice = visit(api, "alice");
    const first = await alice.post("/open");
    assertIncludes(first.html, theirs.id);
    assertIncludes(first.html, "neither reads nor changes it");
    assertEquals(
      (await alice.post("/collections/setup", { node: "eng" })).status,
      200,
    );
    assertEquals((await alice.post("/kgis", NEW_KGI)).status, 200);
    assertEquals((await alice.post("/retention/sync")).status, 200);
    const [{ id }] = api.live("eng", "kgi").filter((r) => r.name === "Shipped");
    const refused = await alice.post("/measurements", {
      indicator_ref: `eng|${id}`,
      value: 5,
    });
    assertEquals(refused.status, 422);
    assertIncludes(refused.html, "no measurement Collection of its own");

    assertEquals(theirs.retentionDays, 30);
    assertEquals(
      api.records.filter((r) => r.collectionId === theirs.id),
      before,
    );
  },
);

Deno.test(
  "setting up creates only what is missing, and only an administrator may",
  async () => {
    const api = createFakeTenant({
      setUp: false,
      settings: { measurement_retention_months: 6 },
    });
    const carol = visit(api, "carol");
    assertIncludes((await carol.get("/view")).html, "Ask an administrator");
    assertEquals(
      (await carol.post("/collections/setup", { node: "default" })).status,
      403,
    );
    assertEquals(api.collections.length, 0);

    const bob = visit(api, "bob");
    const { html } = await bob.post("/collections/setup", { node: "eng" });
    assertEquals(
      api.collections.map((c) => [c.node, c.name, c.retentionDays]),
      [
        ["eng", "kgi", null],
        ["eng", "kpi", null],
        ["eng", "measurement", 183],
        ["eng", "certification", null],
      ],
    );
    assert(!html.includes("not set up in eng"));
    assertEquals((await bob.post("/kgis", NEW_KGI)).status, 200);
  },
);

Deno.test(
  "an administrator can hand a Collection to Reports, by its ID",
  async () => {
    const api = createFakeTenant({ setUp: false });
    const theirs = api.addCollection("eng", "measurement", 30);
    const bob = visit(api, "bob");
    const adopt = { node: "eng", kind: "measurement" };
    assertEquals(
      (
        await bob.post("/collections/adopt", {
          ...adopt,
          collection_id: "other",
        })
      ).status,
      409,
    );
    assertEquals(
      (
        await visit(api, "dave").post("/collections/adopt", {
          ...adopt,
          collection_id: theirs.id,
        })
      ).status,
      403,
    );
    const adopted = await bob.post("/collections/adopt", {
      ...adopt,
      collection_id: theirs.id,
    });
    assertEquals(adopted.status, 200);
    assertIncludes(adopted.html, "eng (30 d → 395 d)");
    assertEquals(
      theirs.retentionDays,
      30,
      "adopting alone changes no retention",
    );
    await bob.post("/retention/sync");
    assertEquals(theirs.retentionDays, 395);
  },
);

Deno.test(
  "expiry deletes only Reports' own old measurements, and softly",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    const old = addMeasurement(
      api,
      "eng",
      kgi,
      1,
      script("bob"),
      "2025-01-01T00:00:00.000Z",
    );
    const imported = api.insert(
      "eng",
      "measurement",
      { indicatorId: kgi, value: 2, measuredAt: "2025-01-01T00:00:00.000Z" },
      direct("bob"),
    );
    const note = api.insert(
      "eng",
      "measurement",
      { note: "keep me" },
      direct("bob"),
      {
        at: "2025-01-01T00:00:00.000Z",
      },
    );
    const recent = addMeasurement(api, "eng", kgi, 3, script("bob"));
    const markers = api.live("eng", "measurement").length;
    const { html } = await visit(api, "bob").post("/retention/sync");
    assertIncludes(html, "1 older measurements expired");
    const left = api.live("eng", "measurement");
    assertEquals(left.length, markers - 1);
    for (const id of [imported, note, recent]) {
      assert(
        left.some((r) => r.id === id),
        id,
      );
    }
    const deleted = api.record(old);
    assertEquals(
      deleted.versions.map((v) => v.changeKind),
      ["INSERTED", "DELETED"],
    );
    assertEquals(
      deleted.versions[0].data.value,
      1,
      "its history can restore it",
    );
  },
);

Deno.test(
  "expiry preserves incremental measurements of cumulative sum indicators",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(
      api,
      "eng",
      {
        period: "cumulative",
        aggregation: "sum",
        deadline: "2027-12-31T00:00:00.000Z",
      },
      viaReports("alice"),
      "2024-12-01T00:00:00.000Z",
    );
    const older = addMeasurement(
      api,
      "eng",
      kgi,
      100,
      script("bob"),
      "2025-01-01T00:00:00.000Z",
    );
    addMeasurement(api, "eng", kgi, 2, script("bob"));
    const { html } = await visit(api, "bob").post("/retention/sync");
    assertIncludes(html, "102");
    assert(
      api.live("eng", "measurement").some((r) => r.id === older),
      "cumulative sum contribution must not expire",
    );
  },
);

Deno.test(
  "a newer authorized Marketplace selection supersedes an older explicit Certification",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng", {
      measurementMethod: "certified_script",
      scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
    });
    const alice = visit(api, "alice");
    assertEquals(
      (await alice.post(`/kgis/${kgi}/certify`, { expected_version: 1 }))
        .status,
      200,
    );
    api.update(
      kgi,
      {
        measurementMethod: "marketplace_measurement",
        scriptToolVersion: null,
        marketplaceVersion: "acme.sales@2.0.0",
      },
      viaReports("alice"),
      "2026-12-10T00:00:00.000Z",
    );
    addMeasurement(
      api,
      "eng",
      kgi,
      42,
      { subject: "alice", scriptToolVersion: "acme.sales@2.0.0" },
      "2026-12-11T00:00:00.000Z",
    );
    const { html } = await alice.get("/view");
    assert(!html.includes("certification lapsed"), "should be certified");
    assertIncludes(html, "acme.sales@2.0.0");
  },
);

Deno.test(
  "a meaning change after a Marketplace selection invalidates its Certification",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng", {
      measurementMethod: "marketplace_measurement",
      scriptToolVersion: null,
      marketplaceVersion: "acme.sales@2.0.0",
    });
    addMeasurement(
      api,
      "eng",
      kgi,
      42,
      { subject: "alice", scriptToolVersion: "acme.sales@2.0.0" },
      "2026-12-10T00:00:00.000Z",
    );
    const alice = visit(api, "alice");
    const before = await alice.get("/view");
    assert(!before.html.includes("certification lapsed"));
    api.update(
      kgi,
      { unit: "points" },
      viaReports("alice"),
      "2026-12-11T00:00:00.000Z",
    );
    const after = await alice.get("/view");
    assertIncludes(after.html, "certification lapsed");
  },
);

Deno.test(
  "expiry preserves contributions inside the current quarter under short retention",
  async () => {
    const api = createFakeTenant({
      settings: { measurement_retention_months: 1 },
    });
    const kgi = addKgi(
      api,
      "eng",
      {
        period: "quarter",
        aggregation: "sum",
      },
      viaReports("alice"),
      "2024-12-01T00:00:00.000Z",
    );
    const oct = addMeasurement(
      api,
      "eng",
      kgi,
      100,
      script("bob"),
      "2026-10-20T00:00:00.000Z",
    );
    const sep = addMeasurement(
      api,
      "eng",
      kgi,
      50,
      script("bob"),
      "2026-09-15T00:00:00.000Z",
    );
    addMeasurement(api, "eng", kgi, 2, script("bob"));
    const { html } = await visit(api, "bob").post("/retention/sync");
    assertIncludes(html, "102");
    assert(
      api.live("eng", "measurement").some((r) => r.id === oct),
      "current quarter contribution must not expire",
    );
    assert(
      !api.live("eng", "measurement").some((r) => r.id === sep),
      "prior quarter contribution past retention may expire",
    );
  },
);

Deno.test(
  "an open Run omits spending deltas instead of treating prior spend as zero",
  async () => {
    const api = createFakeTenant();
    addDuty(api, "d-work", "eng", "alice");
    addTask(api, "open-1", "eng", { startedByDuty: "d-work", cost: 10 });
    const alice = visit(api, "alice");
    assertEquals((await alice.get("/view")).status, 200);
    const second = await alice.get("/view");
    assertEquals(second.status, 200);
    const spend = section(second.html, "spend");
    assertIncludes(spend, "10");
    assert(
      !spend.includes("+10"),
      "open Run spend must not show a fake +10 delta",
    );
  },
);

// --- F3: who wrote a number ---

Deno.test(
  "only numbers a person or a Script tool wrote count for a KGI",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d1", "eng", "dave");
    const kpi = addKpi(api, "eng", { kgiId: kgi, dutyId: "d1" });
    addMeasurement(api, "eng", kgi, 30, script("bob"));
    addMeasurement(api, "eng", kgi, 15, viaReports("dave"));
    addMeasurement(api, "eng", kgi, 999, model("dave"));
    // Its own claim about itself is no proof.
    addMeasurement(api, "eng", kgi, 500, model("dave"), undefined, {
      sourceKind: "script_tool",
      scriptToolVersion: MEASURE_TOOL,
    });
    addMeasurement(api, "eng", kpi, 12, model("dave"));
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(card(html, "kgi", kgi), "45 <small>tasks</small>");
    assertIncludes(card(html, "kgi", kgi), "2 model values excluded");
    assertIncludes(card(html, "kpi", kpi), "12 <small>tasks</small>");
    assertIncludes(card(html, "kpi", kpi), "self-reported");
  },
);

Deno.test(
  "a Script tool the indicator never named does not count",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    const other = (subject: string): FakeCaller => ({
      subject,
      scriptToolVersion: "acme.sales@2.0.0",
    });
    addMeasurement(api, "eng", kgi, 10, script("bob"));
    addMeasurement(api, "eng", kgi, 999, other("dave"));
    // What the measurement says about its own tool is not believed.
    addMeasurement(api, "eng", kgi, 999, other("dave"), undefined, {
      scriptToolVersion: MEASURE_TOOL,
    });
    const read = async () =>
      card((await visit(api, "bob").get("/view")).html, "kgi", kgi);
    assertIncludes(await read(), "10 <small>tasks</small>");
    assertIncludes(await read(), "2 values from other Script tools excluded");

    // Once an administrator chooses the tool, what it writes from then on counts.
    const chosen = await visit(api, "bob").post(`/kgis/${kgi}/edit`, {
      expected_version: 1,
      target: 100,
      measurement_method: "certified_script",
      script_tool_version: "acme.sales@2.0.0",
    });
    assertEquals(chosen.status, 200);
    assertIncludes(await read(), "10 <small>tasks</small>");
    addMeasurement(
      api,
      "eng",
      kgi,
      7,
      other("dave"),
      new Date(api.now.getTime() + 1).toISOString(),
    );
    api.now = new Date(api.now.getTime() + 60_000);
    assertIncludes(await read(), "17 <small>tasks</small>");

    // A person's number moved to this KGI by another tool is not theirs any more.
    const moved = addMeasurement(
      api,
      "eng",
      "elsewhere",
      500,
      viaReports("bob"),
    );
    api.update(
      moved,
      { indicatorId: kgi },
      { subject: "dave", scriptToolVersion: "acme.sales@2.1.0" },
    );
    // Nor does the first tool count once the KGI names another one.
    addMeasurement(api, "eng", kgi, 999, script("bob"), api.now.toISOString());
    assertIncludes(await read(), "17 <small>tasks</small>");
    assertIncludes(await read(), "4 values from other Script tools excluded");
  },
);

Deno.test(
  "a person's edit of something else does not make a model's number theirs",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    const value = addMeasurement(api, "eng", kgi, 999, model("dave"));
    api.update(value, { note: "checked" }, viaReports("bob"));
    const moved = addMeasurement(api, "eng", "elsewhere", 5, viaReports("bob"));
    api.update(moved, { indicatorId: kgi }, model("dave"));
    // Its indicator and its time are still the model's.
    const retyped = addMeasurement(api, "eng", kgi, 1, model("dave"));
    api.update(
      retyped,
      { value: 20, indicatorId: kgi, status: "ok" },
      viaReports("bob"),
    );
    const shown = card((await visit(api, "bob").get("/view")).html, "kgi", kgi);
    assertIncludes(shown, "— <small>tasks</small>");
    assertIncludes(shown, "3 model values excluded");
  },
);

Deno.test(
  "a value and its writer come from one version, even when it changes meanwhile",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    const value = addMeasurement(api, "eng", kgi, 10, viaReports("bob"));
    const corrected = addMeasurement(api, "eng", kgi, 30, viaReports("bob"));
    let changed = false;
    api.beforeRequest = (name, variables) => {
      // After the Records were read, before their histories are.
      if (
        !changed &&
        name === "Reports_recordVersions" &&
        Object.values(variables).includes(value)
      ) {
        changed = true;
        api.update(value, { value: 999 }, model("dave"));
        api.update(corrected, { value: 5 }, viaReports("bob"));
      }
    };
    const shown = card((await visit(api, "bob").get("/view")).html, "kgi", kgi);
    assert(changed, "the change must land between the two reads");
    assertIncludes(shown, "5 <small>tasks</small>");
    assertIncludes(shown, "1 model value excluded");
  },
);

Deno.test(
  "histories are read in batches, not one request per Record",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    for (let i = 0; i < 200; i += 1) {
      addMeasurement(api, "eng", kgi, 1, script("bob"));
    }
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(card(html, "kgi", kgi), "200 <small>tasks</small>");
    assert(api.requests.length < 60, `${api.requests.length} requests`);
  },
);

Deno.test(
  "a Report across many set-up Nodes batches Collection and kind reads",
  async () => {
    const api = createFakeTenant();
    const alice = api.members.find((m) => m.subject === "alice")!;
    for (let i = 0; i < 8; i += 1) {
      const node = `node-${i}`;
      api.nodes.push({ name: node, isDefault: false });
      alice.nodeRoles[node] = "admin";
      for (const kind of [
        "kgi",
        "kpi",
        "measurement",
        "certification",
        "follow",
      ]) {
        const { id } = api.addCollection(
          node,
          kind,
          kind === "measurement" ? 395 : null,
        );
        api.insert(
          node,
          kind,
          {
            recordKind: "aidash.reports.collection",
            collectionKind: kind,
            collectionId: id,
          },
          viaReports("alice"),
          { at: "2026-11-01T00:00:00.000Z" },
        );
      }
      addKgi(api, node, { name: `Goal ${i}` });
    }
    const { status, html } = await visit(api, "alice").get("/view");
    assertEquals(status, 200);
    assertIncludes(html, "Goal 7");
    assert(
      api.requests.length <= 20,
      `expected batched reads across 10 Nodes, got ${api.requests.length} requests`,
    );
  },
);

Deno.test(
  "a KGI written by someone without the authority is only a proposal",
  async () => {
    const api = createFakeTenant();
    addKgi(api, "eng", { name: "Mine" }, direct("dave"));
    const good = addKgi(api, "eng", { name: "Good", target: 100 });
    api.update(good, { target: 1 }, direct("dave"));
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(html, 'Mine (eng)</span><span class="rp-badge">proposed');
    assertIncludes(html, 'Good (eng)</span><span class="rp-badge">proposed');
  },
);

// --- F4: Nodes ---

Deno.test(
  "a KPI lives in its Duty's Node and serves a KGI of that Node or the Tenant",
  async () => {
    const api = createFakeTenant();
    const tenantKgi = addKgi(api, "default", { scope: "tenant" });
    const defaultKgi = addKgi(api, "default", { name: "Default only" });
    addDuty(api, "d-eng", "eng", "dave");
    const dave = visit(api, "dave");
    const fields = {
      ...NEW_KGI,
      node: "default",
      name: "Reviews",
      duty_id: "d-eng",
    };
    assertEquals(
      (await dave.post("/kpis", { ...fields, kgi_id: defaultKgi })).status,
      422,
    );
    assertEquals(
      (await dave.post("/kpis", { ...fields, kgi_id: tenantKgi })).status,
      200,
    );
    assertEquals(
      api.live("eng", "kpi").filter((r) => r.name === "Reviews").length,
      1,
    );
    assertEquals(
      api.live("default", "kpi").filter((r) => r.name === "Reviews").length,
      0,
    );
  },
);

Deno.test(
  "Records written elsewhere with another Node's ids count for nothing",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d-eng", "eng", "dave");
    addMeasurement(api, "eng", kgi, 10, script("bob"));
    addMeasurement(api, "default", kgi, 500, script("carol"));
    const stray = addKpi(
      api,
      "default",
      { kgiId: kgi, dutyId: "d-eng" },
      direct("carol"),
    );
    const kpi = addKpi(api, "eng", { kgiId: kgi, dutyId: "d-eng" });
    api.insert(
      "default",
      "certification",
      {
        targetKind: "kpi",
        kpiId: kpi,
        certifiedVersion: 1,
        certifiedAt: "2026-12-02T00:00:00Z",
      },
      viaReports("alice"),
    );
    const { html } = await visit(api, "alice").get("/view");
    assertIncludes(card(html, "kgi", kgi), "10 <small>tasks</small>");
    assert(!html.includes(`<article id="kpi-${stray}"`));
    assertIncludes(html, "names a Duty that is not in this Node");
    assertIncludes(
      section(html, "uncertified_kpis"),
      `<article id="kpi-${kpi}"`,
    );
  },
);

Deno.test(
  "two viewers see what their own Nodes hold, and only its administrators certify",
  async () => {
    const api = createFakeTenant();
    const tenantKgi = addKgi(api, "default", {
      scope: "tenant",
      name: "Revenue",
    });
    const engKgi = addKgi(api, "eng", { name: "Eng throughput" });
    addDuty(api, "d-eng", "eng", "dave");
    const kpi = addKpi(api, "eng", { kgiId: engKgi, dutyId: "d-eng" });

    const carol = visit(api, "carol");
    const seen = (await carol.get("/view")).html;
    assertIncludes(seen, "Revenue");
    assert(!seen.includes("Eng throughput"));
    assert(!seen.includes("Duty d-eng"));
    assertEquals(
      (await carol.post(`/kpis/${kpi}/certify`, { expected_version: 1 }))
        .status,
      404,
    );

    const dave = visit(api, "dave");
    assertIncludes((await dave.get("/view")).html, "Eng throughput");
    assertEquals(
      (await dave.post(`/kpis/${kpi}/certify`, { expected_version: 1 })).status,
      403,
    );
    const bob = visit(api, "bob");
    assertEquals(
      (await bob.post(`/kgis/${tenantKgi}/certify`, { expected_version: 1 }))
        .status,
      403,
    );
    const { html } = await bob.post(`/kpis/${kpi}/certify`, {
      expected_version: 1,
    });
    assertIncludes(
      section(html, "certified_kpis"),
      'rp-badge-success">certified<',
    );
    const [stored] = api
      .live("eng", "certification")
      .filter((r) => r.kpiId === kpi);
    assertEquals(stored.certifiedVersion, 1);
  },
);

// --- F5: the default Node ---

Deno.test(
  "a default Node out of view is never replaced by another one",
  async () => {
    const api = createFakeTenant();
    addKgi(api, "default", { scope: "tenant", name: "Revenue" });
    // A Tenant KGI outside the default Node is no Tenant KGI.
    addKgi(api, "eng", { scope: "tenant", name: "Impostor" });
    const erin = visit(api, "erin");
    const { html } = await erin.post("/open");
    assert(!html.includes("Revenue"));
    assertIncludes(
      html,
      'Impostor (eng)</span><span class="rp-badge">proposed',
    );
    assertIncludes((await erin.get("/forms/follow")).html, "outside this view");
    const refused = await erin.post("/follows", { name: "Mine" });
    assertEquals(refused.status, 422);
    assertIncludes(refused.html, "default Node, which is outside this view");
    assertEquals(
      api.live("eng", "follow").filter((r) => r.subject === "erin"),
      [],
    );
  },
);

Deno.test(
  "a Placement on one Node does not make it the default Node",
  async () => {
    const api = createFakeTenant();
    const placed = api.callers.get("viewer-alice");
    assert(placed?.placement);
    placed.placement.node = "eng";
    const alice = visit(api, "alice");
    await alice.post("/kgis", { ...NEW_KGI, scope: "tenant" });
    assertEquals(
      api.live("default", "kgi").filter((r) => r.name === "Shipped").length,
      1,
    );
  },
);

// --- F6, F12: what the page asks the dashboard to open ---

Deno.test(
  "decisions match the Kanban, once per Card, with a way to each",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng", {}, direct("bob"));
    api.update(kgi, { ownerId: "gone" }, viaReports("alice"));
    addTask(api, "a", "eng", { kanbanColumn: "your_turn", threadId: "card-a" });
    addTask(api, "b", "eng", { kanbanColumn: "stuck", threadId: "card-b" });
    addTask(api, "c", "eng", { kanbanColumn: "doing", threadId: "card-c" });
    const decision = {
      node: "eng",
      cardNumber: 7,
      waitingSince: "2026-12-16T11:00:00Z",
      waitingSeconds: 3600,
    };
    api.decisions = [
      {
        ...decision,
        id: "q1",
        kind: "question",
        cardThreadId: "card-a",
        link: "/x",
      },
      {
        ...decision,
        id: "q2",
        kind: "approval",
        cardThreadId: "card-a",
        link: "/x",
      },
      {
        ...decision,
        id: "q3",
        kind: "catalog_approval",
        cardThreadId: null,
        cardNumber: null,
        link: "/settings?view=registry&tenant=acme&node=eng&request=q3",
      },
    ];
    const { html } = await visit(api, "bob").get("/view");
    const pending = section(html, "pending_decisions");
    assertEquals(
      openRequests(pending).map((o) => [o.target, o.id, o.params.node ?? null]),
      [
        ["card", "card-a", "eng"],
        ["catalog_request", "q3", "eng"],
      ],
    );
    assertIncludes(pending, `href="#kgi-${kgi}"`);
    assertIncludes(pending, `for an unknown time`);
    assertEquals(
      openRequests(section(html, "stopped_work")).map((o) => o.id),
      ["card-b"],
    );
    // carol may not decide about eng, so she is not asked.
    const carols = (await visit(api, "carol").get("/view")).html;
    assert(!carols.includes("KGI awaiting takeover"));
  },
);

Deno.test(
  "a Duty opens for its requester and administrators, wherever it is listed",
  async () => {
    const api = createFakeTenant();
    addDuty(api, "d1", "eng", "dave");
    addDuty(api, "d2", "eng", "dave", { halt: "failures" });
    const opened = async (who: string, id: string) =>
      openRequests(
        section((await visit(api, who).get("/view")).html, id),
      ).filter((o) => o.target === "duty");
    const open = (id: string) => ({
      target: "duty",
      id,
      params: { node: "eng" },
    });
    for (const who of ["dave", "alice"]) {
      assertEquals(
        (await opened(who, "duty_finished_tasks")).map((o) => o.id).sort(),
        ["d1", "d2"],
      );
      assertEquals(await opened(who, "stopped_work"), [open("d2")]);
    }
    // The dashboard would list neither for bob, so there is no way in.
    assertEquals(await opened("bob", "duty_finished_tasks"), []);
    assertEquals(await opened("bob", "stopped_work"), []);
  },
);

Deno.test("each Goal judgment is counted, and what is met folds", async () => {
  const api = createFakeTenant();
  addDuty(api, "d1", "eng", "dave");
  assertIncludes(
    section((await visit(api, "dave").get("/view")).html, "goal_judgments"),
    "No Goal judgments",
  );
  for (const [id, goalJudgment] of [
    ["t1", "met"],
    ["t2", "not_yet"],
    ["t3", "impossible"],
    ["t4", null],
  ] as const) {
    addTask(api, id, "eng", {
      startedByDuty: "d1",
      endedAt: "2026-12-15T00:00:00.000Z",
      goalJudgment,
    });
  }
  const report = await loadReport(appApi(api, "viewer-dave"), {
    now: api.now,
    settings: DEFAULT_PLACEMENT_SETTINGS,
  });
  assertEquals(
    [...report.tasks]
      .sort((a, b) => a.id.localeCompare(b.id))
      .map((t) => t.goalJudgment),
    ["met", "not_yet_met", "impossible", null],
  );
  const html = section(
    (await visit(api, "dave").get("/view")).html,
    "goal_judgments",
  );
  for (const words of ["met 1", "not yet met 1", "impossible 1", "Task t2"]) {
    assertIncludes(html, words);
  }
  assertEquals(html.includes("Task t4"), false);
});

// --- F8: measurements ---

Deno.test(
  "the measurement Duty carries the indicator's own pinned tool, for its setter",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(
      api,
      "eng",
      { timeZone: "Asia/Tokyo" },
      viaReports("bob"),
    );
    const duty = openRequests(
      card((await visit(api, "bob").get("/view")).html, "kgi", kgi),
    );
    assertEquals(duty, [
      {
        target: "duty_template",
        id: "reports.measurement",
        params: {
          node: "eng",
          indicator_id: kgi,
          indicator_kind: "kgi",
          name: "Throughput",
          script_tool: MEASURE_TOOL,
          time_zone: "Asia/Tokyo",
        },
      },
    ]);
    const others = card(
      (await visit(api, "alice").get("/view")).html,
      "kgi",
      kgi,
    );
    assertEquals(openRequests(others), []);
  },
);

Deno.test(
  "naming the Marketplace method certifies nothing until that version measured",
  async () => {
    const api = createFakeTenant();
    const bob = visit(api, "bob");
    const fields = {
      ...NEW_KGI,
      measurement_method: "marketplace_measurement",
    };
    assertEquals((await bob.post("/kgis", fields)).status, 422);
    for (const pin of ["acme.missing@1.0.0", "no-version", MEASURE_TOOL]) {
      assertEquals(
        (await bob.post("/kgis", { ...fields, marketplace_version: pin }))
          .status,
        422,
        pin,
      );
    }
    const created = await bob.post("/kgis", {
      ...fields,
      marketplace_version: "acme.sales@2.0.0",
    });
    assertEquals(created.status, 200);
    const [{ id }] = api.live("eng", "kgi").filter((r) => r.name === "Shipped");
    assertIncludes(
      card(created.html, "kgi", id),
      "has not written a measurement yet",
    );

    addMeasurement(api, "eng", id, 5, {
      subject: "bob",
      scriptToolVersion: "acme.sales@1.0.0",
    });
    assertIncludes(
      card((await bob.get("/view")).html, "kgi", id),
      "has not written a measurement yet",
    );
    addMeasurement(api, "eng", id, 5, {
      subject: "bob",
      scriptToolVersion: "acme.sales@2.0.0",
    });
    assertIncludes(
      card((await bob.get("/view")).html, "kgi", id),
      "certified (Marketplace acme.sales@2.0.0)",
    );
  },
);

Deno.test(
  "a failed measurement shows with the last good value, until one succeeds",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addMeasurement(
      api,
      "eng",
      kgi,
      42,
      script("bob"),
      "2026-12-14T18:00:00.000Z",
    );
    addMeasurement(
      api,
      "eng",
      kgi,
      null,
      script("bob"),
      "2026-12-15T18:00:00.000Z",
      {
        status: "failed",
        error: "no data",
      },
    );
    const bob = visit(api, "bob");
    const { html } = await bob.get("/view");
    assertIncludes(card(html, "kgi", kgi), "no data. Last good: 42");
    assertIncludes(section(html, "stopped_work"), "last good 42");
    addMeasurement(
      api,
      "eng",
      kgi,
      1,
      script("bob"),
      "2026-12-16T03:00:00.000Z",
    );
    assert(!(await bob.get("/view")).html.includes("no data"));
  },
);

Deno.test(
  "a manual measurement is written in the indicator's unit and counts at once",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng", { unit: "prs" });
    const dave = visit(api, "dave");
    const { html } = await dave.post("/measurements", {
      indicator_ref: `eng|${kgi}`,
      value: 12.5,
      unit: "hours",
    });
    assertIncludes(card(html, "kgi", kgi), "12.5 <small>prs</small>");
    const [stored] = api
      .live("eng", "measurement")
      .filter((r) => r.indicatorId === kgi);
    assertEquals([stored.unit, stored.sourceKind], ["prs", "manual"]);
    assertEquals(
      (
        await dave.post("/measurements", {
          indicator_ref: `default|${kgi}`,
          value: 1,
        })
      ).status,
      422,
    );
  },
);

// --- F9: leaving, taking over, ending, certifying ---

Deno.test(
  "a KGI passes to its successor, or waits for an administrator to take it",
  async () => {
    const api = createFakeTenant();
    const passed = addKgi(api, "eng", { ownerId: "gone", successorId: "dave" });
    const waiting = addKgi(api, "eng", { ownerId: "gone", name: "Waiting" });
    const mine = addKgi(api, "eng", { name: "Mine" }, viaReports("bob"));
    const bob = visit(api, "bob");
    const { html } = await bob.get("/view");
    assertIncludes(card(html, "kgi", passed), "taken over by Dave");
    assertIncludes(card(html, "kgi", waiting), "awaiting takeover");
    for (const id of [passed, mine]) {
      assertEquals(
        (await bob.post(`/kgis/${id}/takeover`, { expected_version: 1 }))
          .status,
        422,
        "only a waiting KGI can be taken over",
      );
    }
    assertEquals(
      (
        await visit(api, "dave").post(`/kgis/${waiting}/takeover`, {
          expected_version: 1,
        })
      ).status,
      403,
    );
    const taken = await bob.post(`/kgis/${waiting}/takeover`, {
      expected_version: 1,
    });
    assertEquals(taken.status, 200);
    assertEquals(api.latest(api.record(waiting)).data.ownerId, "bob");
    assert(!card(taken.html, "kgi", waiting).includes("awaiting takeover"));
  },
);

Deno.test("losing the Node is leaving, for every viewer alike", async () => {
  const api = createFakeTenant();
  // carol is still in the Tenant, but not in eng.
  const kgi = addKgi(api, "eng", { ownerId: "carol" });
  for (const viewer of ["alice", "bob", "dave", "erin"]) {
    const { html } = await visit(api, viewer).get("/view");
    assertIncludes(card(html, "kgi", kgi), "awaiting takeover");
  }
});

Deno.test("an ended KGI stays ended, whatever is written later", async () => {
  const api = createFakeTenant();
  const kgi = addKgi(api, "eng");
  addDuty(api, "d1", "eng", "dave");
  const kpi = addKpi(api, "eng", { kgiId: kgi, dutyId: "d1" });
  const bob = visit(api, "bob");
  await bob.post(`/kgis/${kgi}/end`, { expected_version: 1 });
  api.update(kgi, { status: "active", target: 1 }, direct("alice"));
  const { html } = await bob.get("/view");
  assertIncludes(
    card(html, "kgi", kgi),
    "Ended KGIs are never deleted or reopened",
  );
  assertIncludes(card(html, "kgi", kgi), "target 100");
  assertIncludes(card(html, "kpi", kpi), "KGI ended");
  assertIncludes(section(html, "duties_without_kgi"), "relink needed");
  assertEquals(
    (await bob.post(`/kgis/${kgi}/edit`, { expected_version: 3, target: 5 }))
      .status,
    422,
  );
});

Deno.test(
  "a Certification survives a new target and its writer's leaving",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d1", "eng", "dave");
    const kpi = addKpi(api, "eng", { kgiId: kgi, dutyId: "d1" });
    const bob = visit(api, "bob");
    await bob.post(`/kpis/${kpi}/certify`, { expected_version: 1 });
    await visit(api, "dave").post(`/kpis/${kpi}/edit`, {
      expected_version: 1,
      target: 50,
    });
    api.members = api.members.filter((m) => m.subject !== "bob");
    const shown = card(
      (await visit(api, "alice").get("/view")).html,
      "kpi",
      kpi,
    );
    assertIncludes(shown, 'rp-badge-success">certified<');
    assertIncludes(shown, "certifier left (kept)");
    assertIncludes(shown, "target 50");
  },
);

Deno.test(
  "changing the meaning lapses a Certification for good, even when changed back",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d1", "eng", "dave");
    const kpi = addKpi(api, "eng", { kgiId: kgi, dutyId: "d1" });
    const bob = visit(api, "bob");
    await bob.post(`/kpis/${kpi}/certify`, { expected_version: 1 });
    await bob.post(`/kpis/${kpi}/edit`, { expected_version: 1, unit: "hours" });
    const { html } = await bob.post(`/kpis/${kpi}/edit`, {
      expected_version: 2,
      unit: "tasks",
    });
    assertIncludes(section(html, "uncertified_kpis"), "certification lapsed");
    assertIncludes(section(html, "uncertified_kpis"), "meaning changed (unit)");
    const again = await bob.post(`/kpis/${kpi}/certify`, {
      expected_version: 3,
    });
    assertIncludes(
      section(again.html, "certified_kpis"),
      'rp-badge-success">certified<',
    );
  },
);

Deno.test(
  "what a Certification says about itself is not believed",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d1", "eng", "dave");
    const kpi = addKpi(api, "eng", { kgiId: kgi, dutyId: "d1" });
    const claim = {
      targetKind: "kpi",
      kpiId: kpi,
      certifiedVersion: 1,
      certifiedAt: "2026-12-02T00:00:00Z",
      certifiedBy: "bob",
      snapshot: { unit: "tasks" },
    };
    api.insert("eng", "certification", claim, direct("dave"));
    api.insert(
      "eng",
      "certification",
      { ...claim, certifiedVersion: 99 },
      viaReports("bob"),
    );
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(
      section(html, "uncertified_kpis"),
      `<article id="kpi-${kpi}"`,
    );
    assertIncludes(card(html, "kpi", kpi), "authority cannot be shown");
  },
);

Deno.test(
  "nobody certifies, ends or edits a version they did not see",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    const bob = visit(api, "bob");
    api.update(kgi, { unit: "hours" }, viaReports("alice"));
    for (const action of ["certify", "end", "edit"]) {
      const { status, html } = await bob.post(`/kgis/${kgi}/${action}`, {
        expected_version: 1,
      });
      assertEquals(status, 409, action);
      assertIncludes(html, "now v2");
      assertIncludes(html, `<article id="kgi-${kgi}"`);
    }
    assertEquals((await bob.post(`/kgis/${kgi}/certify`)).status, 409);
  },
);

Deno.test(
  "Carry-over holds for the one version change an administrator allowed",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d1", "eng", "dave");
    const kpi = addKpi(api, "eng", {
      kgiId: kgi,
      dutyId: "d1",
      measurementMethod: "marketplace_measurement",
      scriptToolVersion: null,
      marketplaceVersion: "acme.sales@2.0.0",
    });
    const bob = visit(api, "bob");
    await bob.post(`/kpis/${kpi}/certify`, { expected_version: 1 });
    const kept = await bob.post(`/kpis/${kpi}/edit`, {
      expected_version: 1,
      marketplace_version: "acme.sales@2.1.0",
      carry_over: "true",
    });
    assertIncludes(
      section(kept.html, "certified_kpis"),
      'rp-badge-success">certified<',
    );
    // dave may edit the KPI, but his tick is not an administrator's word.
    const lapsed = await visit(api, "dave").post(`/kpis/${kpi}/edit`, {
      expected_version: 2,
      marketplace_version: "acme.sales@2.0.0",
      carry_over: "true",
    });
    assertIncludes(
      section(lapsed.html, "uncertified_kpis"),
      "marketplace version",
    );
  },
);

Deno.test("a malformed Record is left out and named, not fatal", async () => {
  const api = createFakeTenant();
  const good = addKgi(api, "eng");
  api.insert("eng", "kgi", { scope: "node", name: 5 }, viaReports("alice"));
  api.insert(
    "eng",
    "measurement",
    { indicatorId: good, value: "9" },
    script("bob"),
  );
  api.insert("eng", "certification", { kgiId: good }, viaReports("alice"));
  const { status, html } = await visit(api, "bob").get("/view");
  assertEquals(status, 200);
  assertIncludes(html, `<article id="kgi-${good}"`);
  assertIncludes(html, "Left out of this Report");
  assertIncludes(html, "name is missing");
});

// --- F10: follows ---

Deno.test(
  "a person holds several follows, each with its own Report Duty settings",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d-mine", "eng", "dave");
    addDuty(api, "d-other", "eng", "bob");
    const dave = visit(api, "dave");
    const all = await dave.post("/follows", {
      name: "Everything",
      mode: "all_followed",
      batch_minutes: 30,
    });
    assertEquals(all.status, 200);
    const some = await dave.post("/follows", {
      name: "Just these",
      mode: "selected",
      duty_ids: "d-other",
      kgi_ids: kgi,
      every_time: "true",
      batch_minutes: 30,
    });
    assertEquals(some.status, 200);
    const stored = api
      .live("default", "follow")
      .filter((r) => r.recordKind === "aidash.reports.follow");
    assertEquals(
      stored.map((r) => r.name),
      ["Everything", "Just these"],
    );
    assertEquals(stored[0].link, "/nodes/default/apps/plc-reports");

    const drawer = await dave.get("/forms/follow");
    assertEquals(
      openRequests(drawer.html).map((o) => o.params),
      [
        {
          node: "default",
          follow_id: stored[0].id,
          name: "Everything",
          trigger_duty_ids: "d-mine",
        },
        {
          node: "default",
          follow_id: stored[1].id,
          name: "Just these",
          trigger_duty_ids: "d-other",
        },
      ],
    );
  },
);

Deno.test(
  "a follow can name only what its follower can read, and only they change it",
  async () => {
    const api = createFakeTenant();
    const hidden = addKgi(api, "eng");
    const carol = visit(api, "carol");
    for (const fields of [
      { kgi_ids: hidden },
      { node_ids: "eng" },
      {},
      { node_ids: "default", batch_minutes: 0 },
      { node_ids: "default", batch_minutes: 10_081 },
    ] as Array<Record<string, string | number>>) {
      const { status } = await carol.post("/follows", {
        name: "Mine",
        mode: "selected",
        ...fields,
      });
      assertEquals(status, 422, JSON.stringify(fields));
    }
    await carol.post("/follows", { name: "Mine", mode: "all_followed" });
    const [{ id }] = api
      .live("default", "follow")
      .filter((r) => r.subject === "carol" && r.name === "Mine");
    assertEquals(
      (
        await visit(api, "dave").post(`/follows/${id}/end`, {
          expected_version: 1,
        })
      ).status,
      404,
    );
    // dave rewrites it directly; it is no longer carol's own word.
    api.update(id, { nodeIds: ["default"], mode: "selected" }, direct("dave"));
    assertEquals(
      (await carol.post(`/follows/${id}/end`, { expected_version: 2 })).status,
      404,
    );
  },
);

Deno.test("a follow can be edited to every completion, and ended", async () => {
  const api = createFakeTenant();
  addKgi(api, "default", { scope: "tenant" });
  const carol = visit(api, "carol");
  await carol.post("/follows", { name: "Mine", batch_minutes: 5 });
  const [{ id }] = api
    .live("default", "follow")
    .filter((r) => r.name === "Mine");
  assertIncludes((await carol.get(`/forms/follow/${id}`)).html, 'value="5"');
  const edited = await carol.post(`/follows/${id}/edit`, {
    expected_version: 1,
    name: "Mine",
    mode: "all_followed",
    every_time: "true",
  });
  assertEquals(edited.status, 200);
  assertIncludes((await carol.get("/forms/follow")).html, "every completion");
  await carol.post(`/follows/${id}/end`, { expected_version: 2 });
  assert(!(await carol.get("/forms/follow")).html.includes("Mine"));
});

// --- F11: pages ---

Deno.test("every kind is read past the first page", async () => {
  const api = createFakeTenant();
  addDuty(api, "d1", "eng", "dave");
  for (let i = 0; i < 1001; i += 1) {
    addTask(api, `t${String(i).padStart(5, "0")}`, "eng", {
      startedByDuty: "d1",
      endedAt: "2026-12-15T00:00:00.000Z",
      cost: 1,
    });
    addDuty(api, `x${String(i).padStart(5, "0")}`, "eng", "dave");
    api.decisions.push({
      id: `q${String(i).padStart(5, "0")}`,
      kind: "question",
      node: "eng",
      cardThreadId: `waiting-${i}`,
      cardNumber: i,
      waitingSince: "2026-12-16T00:00:00Z",
      waitingSeconds: 1,
      link: null,
    });
    api.budgets.push({
      id: `b${String(i).padStart(5, "0")}`,
      scopeKind: "duty",
      scopeRef: "d1",
      period: "month",
      softLimitNanocredits: null,
      hardLimitNanocredits: 1,
      spentNanocredits: 0,
      standing: "under",
    });
    api.members.push({
      subject: `p${i}`,
      displayName: `P${i}`,
      nodeRoles: { eng: "member" },
    });
  }
  const last = addKgi(api, "eng", { ownerId: "p1000" });
  const loaded = await loadReport(appApi(api, "viewer-dave"), {
    now: api.now,
    settings: DEFAULT_PLACEMENT_SETTINGS,
  });
  const { report } = loaded;
  assertEquals(
    report.dutyFinishedTasks.find((d) => d.dutyId === "d1")?.finishedCount,
    1001,
  );
  assertEquals(report.spend.periodTotal, 1001);
  assertEquals(report.pendingDecisions.length, 1001);
  assertEquals(report.spend.budgets.length, 1001);
  assertEquals(loaded.duties.length, 1002);
  assertEquals(report.kgis.find((k) => k.id === last)?.lifecycle, "active");
});

Deno.test("Records and histories are read past the first page", async () => {
  const api = createFakeTenant();
  const kgi = addKgi(api, "eng");
  const edited = addMeasurement(api, "eng", kgi, 0, model("dave"));
  for (let i = 0; i < 150; i += 1) {
    api.update(edited, { note: i }, viaReports("bob"));
  }
  for (let i = 0; i < 1100; i += 1) {
    addMeasurement(api, "eng", kgi, 1, script("bob"));
  }
  const shown = card((await visit(api, "bob").get("/view")).html, "kgi", kgi);
  assertIncludes(shown, "1,100 <small>tasks</small>");
  assertIncludes(shown, "1 model value excluded");
});

// --- F13: the previous Report, and spend ---

Deno.test(
  "changes are measured from the viewer's own previous Report",
  async () => {
    const api = createFakeTenant();
    const kgi = addKgi(api, "eng");
    addDuty(api, "d1", "eng", "dave");
    addMeasurement(api, "eng", kgi, 10, script("bob"));
    addTask(api, "t1", "eng", {
      startedByDuty: "d1",
      endedAt: "2026-12-10T00:00:00.000Z",
      cost: 2,
    });
    const dave = visit(api, "dave");
    const first = await dave.post("/open");
    assertIncludes(first.html, "no earlier Report to compare with");
    assert(!card(first.html, "kgi", kgi).includes("since the last Report"));

    // The same month, an hour later: the period itself has not changed.
    api.now = new Date("2026-12-16T13:00:00Z");
    addMeasurement(
      api,
      "eng",
      kgi,
      7,
      script("bob"),
      "2026-12-16T12:30:00.000Z",
    );
    addTask(api, "t2", "eng", {
      startedByDuty: "d1",
      endedAt: "2026-12-16T12:30:00.000Z",
      cost: 3,
    });
    for (const html of [
      (await dave.post("/open")).html,
      // A refresh is the same Report, not another one.
      (await dave.get("/view")).html,
      (await dave.get("/view")).html,
    ]) {
      assertIncludes(card(html, "kgi", kgi), "+7 since the last Report");
      assertIncludes(section(html, "duty_finished_tasks"), "+1");
      assertIncludes(section(html, "spend"), "+3");
    }
    api.now = new Date("2026-12-16T14:00:00Z");
    assertIncludes(
      card((await dave.post("/open")).html, "kgi", kgi),
      "no change since the last Report",
    );
    assertIncludes(
      (await visit(api, "bob").post("/open")).html,
      "no earlier Report to compare with",
    );
    const openings = api
      .live("default", "follow")
      .filter((r) => r.recordKind === "aidash.reports.opened");
    assertEquals(
      openings.map((r) => r.subject),
      ["dave", "bob"],
    );
    assert(!JSON.stringify(openings).includes(kgi), "openings hold times only");
  },
);

Deno.test("a correction since the previous Report is a change", async () => {
  const api = createFakeTenant();
  const kgi = addKgi(api, "eng");
  const value = addMeasurement(api, "eng", kgi, 10, script("bob"));
  await visit(api, "dave").post("/open");
  api.now = new Date("2026-12-16T13:00:00Z");
  api.update(value, { value: 20 }, viaReports("bob"));
  const { html } = await visit(api, "dave").post("/open");
  assertIncludes(card(html, "kgi", kgi), "+10 since the last Report");
});

Deno.test(
  "a change is shown only against a value that is known and meant the same",
  async () => {
    const cases: Array<
      [string, string | null, (api: FakeAppApi, kgi: string) => void]
    > = [
      ["kept", "+10 since the last Report", () => {}],
      [
        "the measurement's version of then is gone",
        null,
        (api) => {
          for (const record of api.records) {
            if (record.versions.length > 1) record.versions.shift();
          }
        },
      ],
      [
        "another aggregation",
        null,
        (api, kgi) =>
          api.update(kgi, { aggregation: "latest" }, viaReports("bob")),
      ],
      [
        "another unit",
        null,
        (api, kgi) => api.update(kgi, { unit: "days" }, viaReports("bob")),
      ],
      [
        "another name",
        "+10 since the last Report",
        (api, kgi) => api.update(kgi, { name: "Renamed" }, viaReports("bob")),
      ],
    ];
    for (const [title, change, alter] of cases) {
      const api = createFakeTenant();
      const kgi = addKgi(api, "eng", {}, viaReports("bob"));
      const value = addMeasurement(api, "eng", kgi, 10, script("bob"));
      addMeasurement(api, "eng", kgi, 3, script("bob"));
      await visit(api, "dave").post("/open");
      api.now = new Date("2026-12-16T13:00:00Z");
      api.update(value, { value: 20 }, script("bob"));
      alter(api, kgi);
      const shown = card(
        (await visit(api, "dave").post("/open")).html,
        "kgi",
        kgi,
      );
      assert(
        change === null
          ? !shown.includes("since the last Report")
          : shown.includes(change),
        `${title}: ${shown}`,
      );
    }
  },
);

Deno.test(
  "a measurement deleted since the last Report is a change",
  async () => {
    const open = async (api: FakeAppApi, kgi: string) =>
      card((await visit(api, "dave").post("/open")).html, "kgi", kgi);
    const tenant = async () => {
      const api = createFakeTenant();
      const kgi = addKgi(api, "eng", { period: "cumulative", deadline: null });
      const gone = addMeasurement(api, "eng", kgi, 10, script("bob"));
      addMeasurement(api, "eng", kgi, 3, script("bob"));
      await open(api, kgi);
      api.now = new Date("2026-12-16T13:00:00Z");
      return { api, kgi, gone };
    };

    const deleted = await tenant();
    deleted.api.remove(deleted.gone, viaReports("bob"));
    assertIncludes(
      await open(deleted.api, deleted.kgi),
      "-10 since the last Report",
    );
    // It was gone already when this Report was shown.
    deleted.api.now = new Date("2026-12-16T14:00:00Z");
    assertIncludes(
      await open(deleted.api, deleted.kgi),
      "no change since the last Report",
    );
    // Restored, it counts again; it did not in the Report before.
    deleted.api.now = new Date("2026-12-16T15:00:00Z");
    deleted.api.restore(deleted.gone, viaReports("bob"));
    assertIncludes(
      await open(deleted.api, deleted.kgi),
      "+10 since the last Report",
    );

    // Its versions of then are pruned: the value of then is unknown.
    const pruned = await tenant();
    pruned.api.remove(pruned.gone, viaReports("bob"));
    pruned.api.records.find((r) => r.id === pruned.gone)?.versions.shift();
    assert(
      !(await open(pruned.api, pruned.kgi)).includes("since the last Report"),
    );

    // Purged after 30 days, it leaves nothing that tells it was there.
    const purged = await tenant();
    purged.api.records = purged.api.records.filter((r) => r.id !== purged.gone);
    purged.api.now = new Date("2027-01-16T13:00:00Z");
    assert(
      !(await open(purged.api, purged.kgi)).includes("since the last Report"),
    );
  },
);

Deno.test(
  "a measurement corrected out of what it counted in is a change",
  async () => {
    const corrected = async (patch: object) => {
      const api = createFakeTenant();
      const kgi = addKgi(api, "eng");
      const moved = addMeasurement(api, "eng", kgi, 10, script("bob"));
      // More newer ones than are read to find the last good value.
      for (let time = 0; time < 25; time += 1) {
        addMeasurement(
          api,
          "eng",
          kgi,
          1,
          script("bob"),
          "2026-12-11T03:00:00.000Z",
        );
      }
      const open = async () =>
        card((await visit(api, "dave").post("/open")).html, "kgi", kgi);
      assertIncludes(await open(), "35 <small>tasks</small>");
      api.now = new Date("2026-12-16T13:00:00Z");
      api.update(moved, patch, viaReports("bob"));
      const after = await open();
      assertIncludes(after, "25 <small>tasks</small>");
      assertIncludes(after, "-10 since the last Report");
    };
    await corrected({ measuredAt: "2026-11-10T03:00:00.000Z" });
    // One that is no usable measurement any more counted then, too.
    await corrected({ measuredAt: "no time" });
  },
);

Deno.test(
  "a measurement changed while a Report is read is a change",
  async () => {
    type Change = (api: FakeAppApi, id: string) => void;
    /** Two Reports, with `change` once the second has read the Records but not
     * yet the history of this one. */
    const during = async (change: Change, before: Change = () => {}) => {
      const api = createFakeTenant();
      const kgi = addKgi(api, "eng");
      const id = addMeasurement(api, "eng", kgi, 10, script("bob"));
      addMeasurement(api, "eng", kgi, 3, script("bob"));
      const open = async () =>
        card((await visit(api, "dave").post("/open")).html, "kgi", kgi);
      assertIncludes(await open(), "13 <small>tasks</small>");
      api.now = new Date("2026-12-16T13:00:00Z");
      before(api, id);
      let changed = false;
      api.beforeRequest = (name, variables) => {
        if (
          changed ||
          name !== "Reports_recordVersions" ||
          !Object.values(variables).includes(id)
        ) {
          return;
        }
        changed = true;
        change(api, id);
      };
      const html = await open();
      assert(changed);
      return html;
    };
    const value =
      (to: unknown): Change =>
      (api, id) =>
        api.update(id, { value: to }, viaReports("bob"));
    const remove: Change = (api, id) => api.remove(id, viaReports("bob"));
    // Any Record may be given the kind that Reports keeps for itself.
    const reserve: Change = (api, id) =>
      api.update(
        id,
        { recordKind: "aidash.reports.measuring" },
        viaReports("bob"),
      );
    for (const html of [
      await during(reserve),
      await during(() => {}, reserve),
      await during(() => {}, value("invalid")),
      await during(remove, value("invalid")),
      await during(
        () => {},
        (api, id) =>
          api.update(id, { indicatorId: "another" }, viaReports("bob")),
      ),
    ]) {
      assertIncludes(html, ">3 <small>tasks</small>");
      assertIncludes(html, "-10 since the last Report");
    }

    assertIncludes(await during(value(4)), "-6 since the last Report");
    assertIncludes(await during(value("invalid")), "-10 since the last Report");
    const removed = await during(remove);
    assertIncludes(removed, ">3 <small>tasks</small>");
    assertIncludes(removed, "-10 since the last Report");
    assertIncludes(
      await during((api, id) => api.restore(id, viaReports("bob")), remove),
      "no change since the last Report",
    );
  },
);

Deno.test("a Record counts only while it is a measurement", async () => {
  const api = createFakeTenant();
  const kgi = addKgi(api, "eng");
  const id = addMeasurement(api, "eng", kgi, 10, script("bob"));
  addMeasurement(api, "eng", kgi, 3, script("bob"));
  const kind = (recordKind: string | null) =>
    api.update(id, { recordKind }, viaReports("bob"));
  const open = async () =>
    card((await visit(api, "dave").post("/open")).html, "kgi", kgi);
  kind("aidash.reports.measuring");
  assertIncludes(await open(), ">3 <small>tasks</small>");
  api.now = new Date("2026-12-16T13:00:00Z");
  kind(null);
  const after = await open();
  assertIncludes(after, "13 <small>tasks</small>");
  assertIncludes(after, "+10 since the last Report");
});

Deno.test("a form says in the drawer why it was refused", async () => {
  const api = createFakeTenant();
  const alice = visit(api, "alice");
  const drawer = { "hx-target": "drawer-error" };
  const refused = await alice.post("/kgis", { name: "" }, drawer);
  assertEquals(refused.status, 422);
  assertIncludes(refused.html, 'role="alert"');
  assert(!refused.html.includes("data-section-id"), "only the reason");
  assertEquals(refused.headers.get("hx-retarget"), null);

  const saved = await alice.post("/kgis", NEW_KGI, drawer);
  assertEquals(saved.status, 200);
  assertEquals(saved.headers.get("hx-retarget"), "#app-content");
  assertEquals(saved.headers.get("hx-trigger"), "aidash:close");
  assertIncludes(saved.html, "data-section-id");

  // What could not be loaded fits the place it was meant for.
  const missing = await alice.get("/forms/kgi/none", { "hx-target": "drawer" });
  assertIncludes(missing.html, 'id="drawer-title"');
  const lost = await alice.get("/nowhere", { "hx-target": "app-content" });
  assertIncludes(lost.html, 'hx-post="/open"');
});

Deno.test("the style sheet knows every choice a field depends on", async () => {
  const api = createFakeTenant();
  addKgi(api, "default", { scope: "tenant" });
  const css = await Deno.readTextFile(
    new URL("../static/styles.css", import.meta.url),
  );
  const alice = visit(api, "alice");
  const used = new Set<string>();
  for (const form of ["kgi", "kpi", "follow"]) {
    const { html } = await alice.get(`/forms/${form}`);
    for (const [, when] of html.matchAll(/data-when="([^"]+)"/g)) {
      used.add(when);
      assertIncludes(css, `[data-when="${when}"]`);
    }
  }
  assertEquals(used.size, 6);
});

Deno.test("the app opens as a page that loads its Report", async () => {
  const bob = visit(createFakeTenant(), "bob");
  const ja = await bob.get("/", { "accept-language": "ja,en;q=0.8" });
  assertIncludes(ja.html, '<html lang="ja"');
  assertIncludes(ja.html, "レポートを作成しています…");
  const { status, html } = await bob.get("/");
  assertEquals(status, 200);
  assertIncludes(html, 'id="app-content"');
  assertIncludes(html, 'id="drawer"');
});

Deno.test("the previous Report is read again with today's access", async () => {
  const api = createFakeTenant();
  addKgi(api, "eng", { name: "Eng only" });
  const dave = visit(api, "dave");
  await dave.post("/open");
  const member = api.members.find((m) => m.subject === "dave");
  assert(member);
  member.nodeRoles = { default: "member" };
  api.now = new Date("2026-12-16T13:00:00Z");
  assert(!(await dave.post("/open")).html.includes("Eng only"));
});

Deno.test(
  "spend comes from Runs; Budgets with other windows stand beside it",
  async () => {
    const api = createFakeTenant();
    api.tenantTimeZone = "UTC";
    for (let i = 1; i <= 6; i += 1) {
      addDuty(api, `d${i}`, "eng", "dave");
      addTask(api, `t${i}`, "eng", {
        startedByDuty: `d${i}`,
        endedAt: "2026-12-10T00:00:00.000Z",
        cost: i,
      });
    }
    // A follow-up Task belongs to the Duty its request came from.
    addTask(api, "child", "eng", {
      parentId: "t6",
      endedAt: "2026-12-11T00:00:00.000Z",
      cost: 10,
      unpriced: 2,
    });
    addTask(api, "last-month", "eng", {
      startedByDuty: "d1",
      endedAt: "2026-11-20T00:00:00.000Z",
      cost: 1000,
    });
    const budget = {
      scopeKind: "duty",
      softLimitNanocredits: null,
      hardLimitNanocredits: 50e9,
    };
    api.budgets = [
      {
        ...budget,
        id: "b1",
        scopeRef: "d1",
        period: "day",
        spentNanocredits: 60e9,
        standing: "hard",
      },
      {
        ...budget,
        id: "b2",
        scopeRef: "d1",
        period: "total",
        spentNanocredits: 1001e9,
        standing: "under",
      },
    ];
    const { html } = await visit(api, "dave").get("/view");
    const spend = section(html, "spend");
    assertIncludes(spend, "31 <small>USD</small>");
    assertIncludes(spend, "2 model calls have no price");
    assertIncludes(spend, "<td>day</td>");
    assertIncludes(spend, "<td>total</td>");
    const top = spend.slice(spend.indexOf("Top 5 Duties"));
    assertEquals(
      [...top.matchAll(/<th scope="row">(Duty d\d)<\/th>/g)].map((m) => m[1]),
      ["Duty d6", "Duty d5", "Duty d4", "Duty d3", "Duty d2"],
    );
    assertIncludes(top, "16 USD");
    const stopped = section(html, "stopped_work");
    assertIncludes(stopped, "<strong>Duty d1</strong>");
    assertIncludes(stopped, "Hard Limit reached");
  },
);

// --- P2: limits ---

Deno.test(
  "two people adding the last KGI at once cannot pass the limit",
  async () => {
    const api = createFakeTenant({ settings: { limits: { node_kgi: 2 } } });
    addKgi(api, "eng");
    let raced = false;
    api.beforeRequest = (name) => {
      if (raced || name !== "Reports_batch") return;
      raced = true;
      // The other request finished in between, with a marker change of its own.
      addKgi(api, "eng", { name: "Theirs" }, viaReports("bob"));
      const marker = api
        .live("eng", "kgi")
        .find((r) => r.collectionKind === "kgi");
      assert(marker);
      api.update(marker.id, { lastAdmission: "theirs" }, viaReports("bob"));
    };
    const { status, html } = await visit(api, "bob").post("/kgis", NEW_KGI);
    assert(raced);
    assertEquals(status, 422);
    assertIncludes(html, "limit of 2 is reached");
    assertEquals(
      api
        .live("eng", "kgi")
        .filter((r) => r.unit)
        .map((r) => r.name),
      [KGI.name, "Theirs"],
    );
  },
);

Deno.test(
  "limits refuse a new KPI, warn about old ones and delete nothing",
  async () => {
    const api = createFakeTenant({ settings: { limits: { duty_kpi: 1 } } });
    const kgi = addKgi(api, "eng");
    addDuty(api, "d1", "eng", "dave");
    addKpi(api, "eng", { kgiId: kgi, dutyId: "d1" });
    addKpi(api, "eng", { kgiId: kgi, dutyId: "d1" }, direct("dave"));
    const { status, html } = await visit(api, "dave").post("/kpis", {
      ...NEW_KGI,
      duty_id: "d1",
      kgi_id: kgi,
    });
    assertEquals(status, 422);
    assertIncludes(html, "KPIs of Duty Duty d1: 2, over the limit of 1");
    assertEquals(
      api.live("eng", "kpi").filter((r) => r.dutyId === "d1").length,
      2,
    );
  },
);

Deno.test(
  "only administrators set KGIs, and bad input is refused with the Report kept",
  async () => {
    const api = createFakeTenant();
    for (const [who, fields, status] of [
      ["dave", NEW_KGI, 403],
      ["bob", { ...NEW_KGI, scope: "tenant" }, 403],
      ["bob", { ...NEW_KGI, node: "default" }, 403],
      ["bob", { ...NEW_KGI, target: "many" }, 422],
      ["bob", { ...NEW_KGI, period: "decade" }, 422],
      ["bob", { ...NEW_KGI, time_zone: "Mars/Base" }, 422],
      ["bob", { ...NEW_KGI, deadline: "soon" }, 422],
      ["bob", { ...NEW_KGI, successor_id: "nobody" }, 422],
      ["bob", { ...NEW_KGI, measurement_method: "self_reported" }, 422],
    ] as const) {
      const reply = await visit(api, who).post("/kgis", fields);
      assertEquals(reply.status, status, JSON.stringify(fields));
      assertIncludes(reply.html, 'data-section-id="kgis"');
    }
    assertEquals(
      api.live("eng", "kgi").filter((r) => r.unit),
      [],
    );
  },
);

Deno.test(
  "only who reads every Thread sets the throughput of the whole Tenant",
  async () => {
    const api = createFakeTenant();
    addTask(api, "1", "eng", { hiddenFrom: ["alice"] });
    const alice = visit(api, "alice");
    const fields = { ...NEW_KGI, scope: "tenant" };
    const kgis = () =>
      api.live("default", "kgi").filter((r) => r.name === "Shipped");
    const refused = await alice.post("/kgis", fields);
    assertEquals(refused.status, 422);
    assertIncludes(refused.html, "read every Thread in every Node");
    assert(!refused.html.includes("Card 1"));
    assertEquals(kgis(), []);

    // Another way to measure does not need every Task.
    const manual = { ...fields, measurement_method: "manual_entry" };
    assertEquals((await alice.post("/kgis", manual)).status, 200);
    const [{ id }] = kgis();
    const changed = await alice.post(`/kgis/${id}/edit`, {
      expected_version: 1,
      measurement_method: "aidash_records",
    });
    assertEquals(changed.status, 422);

    delete api.tasks[0].hiddenFrom;
    assertEquals((await alice.post("/kgis", fields)).status, 200);
    assertEquals(kgis().length, 2);
  },
);

Deno.test(
  "a Japanese viewer reads refusals and reasons in Japanese",
  async () => {
    const api = createFakeTenant();
    for (const member of api.members) member.locale = "ja";
    const kgi = addKgi(api, "eng");
    const viewer = visit(api, "alice");
    await viewer.post(`/kgis/${kgi}/certify`, { expected_version: 1 });
    api.update(kgi, { unit: "hours" }, viaReports("alice"));
    addKgi(api, "eng", { name: "" });

    const { html } = await viewer.get("/view");
    assertIncludes(html, "name がありません");
    assertIncludes(card(html, "kgi", kgi), "意味が変わりました（単位）");
    const stale = await viewer.post(`/kgis/${kgi}/end`, {
      expected_version: 1,
    });
    assertEquals(stale.status, 409);
    assertIncludes(stale.html, "現在 v2");
    const refused = await viewer.post("/kgis", { ...NEW_KGI, target: "many" });
    assertEquals(refused.status, 422);
    assertIncludes(refused.html, "「目標値」には数値を入力してください。");
  },
);
