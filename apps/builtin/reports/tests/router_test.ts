/**
 * The Report Duty's Router, driven the way a Duty drives it: a follow made on
 * the shipped page, a topic Trigger naming it, and the follower's own token.
 */

import {
  parseRouterInput,
  type RouterAction,
  type RouterInput,
  routeReport,
} from "../tools/route_report.ts";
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
  addMeasurement,
  addTask,
  appApi,
  approve,
  approveAll,
  assert,
  assertEquals,
  assertIncludes,
  startRun,
  visit,
} from "./support/harness.ts";
import { sealOf } from "../domain/seal.ts";
import { buildReportRouter } from "../tools/build_report_router.ts";
import { dueChecks } from "../tools/report_clock.ts";

const script = (subject: string): FakeCaller => ({
  subject,
  scriptToolVersion: MEASURE_TOOL,
});

/** bob follows everything of theirs; `d-report` is their Report Duty. */
async function reportDuty(
  fields: Record<string, string | number> = { every_time: "true" },
  seed: (api: FakeAppApi) => void = () => {},
) {
  const api = createFakeTenant();
  approveAll(api);
  const kgi = addKgi(api, "eng");
  addMeasurement(api, "eng", kgi, 60, script("bob"));
  addDuty(api, "d-work", "eng", "bob");
  seed(api);
  const page = await visit(api, "bob").post("/follows", {
    name: "My Report",
    mode: "all_followed",
    ...fields,
  });
  assertEquals(page.status, 200);
  const follow = api
    .live("default", "follow")
    .filter((r) => r.name === "My Report")[0].id;
  addDuty(api, "d-report", "default", "bob", {
    triggers: [
      { id: "t-done", kind: "duty_completed", topic: null, everySeconds: null },
      {
        id: "t-topic",
        kind: "topic",
        topic: `reports.follow.${follow}`,
        everySeconds: null,
      },
    ],
  });
  return { api, kgi, follow };
}

const UNTOLD =
  "Something changed at an earlier check. Open the Report to see it.";
const COMPLETED = { id: "t-done", kind: "duty_completed" };
const DELIVERED = { id: "t-topic", kind: "topic" };
// A Watcher has no Trigger of its own, so its events carry the Duty's id.
const DAILY = { id: "d-report", kind: "watcher" };

function fire(
  api: FakeAppApi,
  trigger: RouterInput["trigger"] = COMPLETED,
  subject = "bob",
  event: unknown = { task_id: "x" },
): Promise<RouterAction> {
  return routeReport(
    parseRouterInput(JSON.stringify({ event, trigger, open_tasks: [] })),
    appApi(api, startRun(api, api.callers.get(`router-${subject}`)!)),
    new Date(api.now),
  );
}

async function appKey(api: FakeAppApi, token: string): Promise<string> {
  const { me } = await appApi(api, token).graphql<{ me: { appKey: string } }>(
    "query Key { me { appKey } }",
  );
  return me.appKey;
}

/** The Delayed Event `sent` reaches the Duty. */
const deliver = (api: FakeAppApi, sent: FakeAppApi["events"][number]) =>
  fire(api, DELIVERED, "bob", sent.payload);

async function refusal(work: Promise<unknown>): Promise<string> {
  try {
    await work;
  } catch (err) {
    return (err as Error).message;
  }
  throw new Error("expected a refusal");
}

Deno.test("an unchanged Report rings nothing and writes nothing", async () => {
  const { api, follow } = await reportDuty();
  assertEquals(await fire(api), { action: "drop" });
  assertEquals(api.notices, []);
  assertEquals(api.record(follow).versions.length, 1);
});

Deno.test(
  "a change rings the follower's bell once, however often it is replayed",
  async () => {
    const { api, kgi } = await reportDuty();
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices, [
      {
        subject: "bob",
        title: "My Report: 1 change",
        body: "KGI Throughput: 65 tasks",
        link: "/nodes/default/apps/plc-reports",
      },
    ]);
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(api.notices.length, 1);
  },
);

Deno.test(
  "a finished Task of a followed Duty is news; another person's Duty is not",
  async () => {
    const { api } = await reportDuty({ every_time: "true" }, (api) => {
      addDuty(api, "d-other", "eng", "dave");
    });
    addTask(api, "1", "eng", {
      startedByDuty: "d-other",
      endedAt: "2026-12-16T11:00:00Z",
    });
    // Its Router ran and started nothing.
    addTask(api, "router", "eng", {
      startedByDuty: "d-work",
      runsScript: true,
      endedAt: "2026-12-16T11:00:00Z",
    });
    assertEquals(await fire(api), { action: "drop" });
    addTask(api, "2", "eng", {
      startedByDuty: "d-work",
      endedAt: "2026-12-16T11:00:00Z",
    });
    assertEquals(await fire(api), { action: "act" });
    assertIncludes(api.notices[0].body, "Duty d-work: 1 finished Tasks");
  },
);

Deno.test(
  "a follow without a trusted baseline takes one and stays silent",
  async () => {
    const { api, follow, kgi } = await reportDuty();
    // Someone else's idea of what was seen is not a baseline.
    api.update(follow, { router: "AAAA" }, { subject: "dave" });
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(api.notices, []);
    addMeasurement(api, "eng", kgi, 1, script("bob"));
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices.length, 1);
  },
);

Deno.test(
  "who lost a Node learns nothing about it from a follow, in any version",
  async () => {
    const { api, kgi, follow } = await reportDuty({
      every_time: "true",
      mode: "selected",
      node_ids: "eng",
      kgi_ids: "",
      duty_ids: "d-work",
    });
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "act" });

    // dave read `eng` before, so dave knows its IDs and can guess its values.
    delete api.members.find((m) => m.subject === "dave")!.nodeRoles.eng;
    const { recordVersions } = await appApi(api, "viewer-dave").graphql<{
      recordVersions: Array<{ data: Record<string, unknown> }>;
    }>(
      `query Seen($node: String!, $id: ID!) {
        recordVersions(node: $node, collectionName: "follow", recordId: $id) { data }
      }`,
      { node: "default", id: follow },
    );
    assertEquals(recordVersions.length, 3);
    const shown = JSON.stringify(recordVersions);
    for (const secret of [kgi, "d-work", '"eng"', "Throughput", "seen"]) {
      assert(!shown.includes(secret), `the follow shows ${secret}`);
    }
    const seal = await sealOf(await appKey(api, "router-dave"));
    const own = await sealOf(await appKey(api, "router-bob"));
    for (const { data } of recordVersions) {
      for (const field of ["selection", "router"]) {
        assertEquals(await seal.open(field, data[field]), null);
        assert(await own.open(field, data[field]), `bob reads ${field}`);
        // One sealed field does not stand in for the other.
        assertEquals(await own.open("another", data[field]), null);
      }
    }
  },
);

Deno.test("a seal's length does not tell how much it holds", async () => {
  const { api } = await reportDuty();
  const seal = await sealOf(await appKey(api, "router-bob"));
  const lengths = await Promise.all(
    [[], ["a"], Array(20).fill("a-node")].map(
      async (value) => (await seal.close("selection", value)).length,
    ),
  );
  assertEquals(new Set(lengths).size, 1);
});

Deno.test(
  "a follow that can no longer be opened says so until it is chosen again",
  async () => {
    const { api, follow } = await reportDuty();
    api.update(follow, { selection: "AAAA" }, viaReports("bob"));
    assertIncludes(await refusal(fire(api)), "save it again");
    const bob = visit(api, "bob");
    assertIncludes(
      (await bob.get("/forms/follow")).html,
      "can no longer be read",
    );
    const saved = await bob.post(`/follows/${follow}/edit`, {
      expected_version: 2,
      name: "My Report",
      mode: "all_followed",
      every_time: "true",
    });
    assertEquals(saved.status, 200);
    assertEquals(await fire(api), { action: "drop" });
  },
);

Deno.test("completions at once open one interval", async () => {
  const { api, kgi } = await reportDuty({ batch_minutes: 30 });
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  // Both have read the follow before either saves it, at different times.
  let waiting = 0;
  let release = () => {};
  const both = new Promise<void>((resolve) => {
    release = resolve;
  });
  api.beforeRequest = (name) => {
    if (name !== "Reports_saveState" || waiting === 2) return;
    waiting += 1;
    if (waiting === 2) release();
    return both;
  };
  const first = fire(api);
  api.now = new Date("2026-12-16T12:00:05Z");
  await Promise.all([first, fire(api)]);
  assertEquals(api.events.length, 1);
  const [opened] = api.events;
  api.now = new Date(opened.deliverAt!);
  assertEquals(await deliver(api, opened), { action: "act" });
  assertEquals(api.notices.length, 1);
});

Deno.test(
  "an interval whose Delayed Event was not sent is asked for again",
  async () => {
    for (const lost of ["before", "after"] as const) {
      const { api, kgi } = await reportDuty({ batch_minutes: 30 });
      addMeasurement(api, "eng", kgi, 5, script("bob"));
      const fail = (name: string) => {
        if (name === "Reports_openBatch") throw new Error("no answer");
      };
      if (lost === "before") api.beforeRequest = fail;
      else api.afterRequest = fail;
      await refusal(fire(api));
      api.beforeRequest = api.afterRequest = null;
      api.now = new Date("2026-12-16T12:10:00Z");
      assertEquals(await fire(api), { action: "act" });
      assertEquals(
        api.events.map((e) => e.deliverAt),
        ["2026-12-16T12:30:00.000Z"],
        lost,
      );
      assertEquals(await fire(api), { action: "drop" });
    }
  },
);

Deno.test("two firings at once tell a change once", async () => {
  const { api, kgi } = await reportDuty();
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  const actions = await Promise.all([fire(api), fire(api)]);
  assertEquals(actions.map((a) => a.action).sort(), ["act", "drop"]);
  assertEquals(api.notices.length, 1);
});

Deno.test(
  "a firing between another's save and its notice does not ring twice",
  async () => {
    const { api, kgi } = await reportDuty();
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    let reached = () => {};
    let release = () => {};
    const atNotice = new Promise<void>((resolve) => {
      reached = resolve;
    });
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    api.beforeRequest = async (name) => {
      if (name !== "Reports_notify") return;
      api.beforeRequest = null;
      reached();
      await held;
    };
    const slow = fire(api);
    await atNotice;
    await fire(api);
    release();
    await slow;
    assertEquals(api.notices.length, 1);
    assertEquals(await fire(api), { action: "drop" });

    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices.map((n) => n.body).slice(1), [
      "KGI Throughput: 70 tasks",
    ]);
  },
);

Deno.test("a notice whose answer was lost does not ring again", async () => {
  const { api, kgi } = await reportDuty();
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  api.afterRequest = (name) => {
    if (name === "Reports_notify") throw new Error("the answer was lost");
  };
  await refusal(fire(api));
  api.afterRequest = null;
  // What changed meanwhile rings on its own.
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  await fire(api);
  assertEquals(await fire(api), { action: "drop" });
  assertEquals(
    api.notices.map((n) => n.body),
    ["KGI Throughput: 65 tasks", "KGI Throughput: 70 tasks"],
  );
});

Deno.test("a firing that lost a race looks again", async () => {
  const { api, kgi, follow } = await reportDuty();
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  api.beforeRequest = (name) => {
    if (name !== "Reports_saveState") return;
    api.beforeRequest = null;
    api.update(follow, { name: "Renamed" }, viaReports("bob"));
  };
  assertEquals(await fire(api), { action: "act" });
  assertEquals(
    api.notices.map((n) => n.title),
    ["Renamed: 1 change"],
  );
});

Deno.test("a notice that failed is told by the next firing", async () => {
  const { api, kgi } = await reportDuty();
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  api.beforeRequest = (name) => {
    if (name === "Reports_notify") throw new Error("the bell is down");
  };
  await refusal(fire(api));
  api.beforeRequest = null;
  assertEquals(await fire(api), { action: "act" });
  assertEquals(api.notices[0].title, "My Report: changed");
  assertEquals(api.notices[0].body, UNTOLD);
  assertEquals(await fire(api), { action: "drop" });
});

Deno.test(
  "completions in one interval wait for one Delayed Event",
  async () => {
    const { api, kgi, follow } = await reportDuty({ batch_minutes: 30 });
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "act" });
    const opened = {
      node: "default",
      topic: `reports.follow.${follow}`,
      payload: { follow_id: follow, deliver_at: "2026-12-16T12:30:00.000Z" },
      key: `reports-batch-${follow}-2026-12-16T12:30:00.000Z`,
      deliverAt: "2026-12-16T12:30:00.000Z",
    };
    assertEquals(api.events, [opened]);

    api.now = new Date("2026-12-16T12:20:00Z");
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(api.events, [opened]);
    assertEquals(api.notices, []);

    api.now = new Date("2026-12-16T12:30:00Z");
    assertEquals(await deliver(api, opened), { action: "act" });
    assertEquals(
      api.notices.map((n) => n.body),
      ["KGI Throughput: 70 tasks"],
    );
    // The same delivery again has nothing left to tell, also when something
    // changed since: that belongs to the next interval.
    assertEquals(await deliver(api, opened), { action: "drop" });
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await deliver(api, opened), { action: "drop" });
    assertEquals(api.notices.length, 1);

    // The next completion opens the next interval.
    api.now = new Date("2026-12-16T12:31:00Z");
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.events[1].deliverAt, "2026-12-16T13:01:00.000Z");
    // The first interval's event says nothing about this one.
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await deliver(api, opened), { action: "drop" });
    assertEquals(api.notices.length, 1);
    // Not even once this one is due: its own event tells it.
    api.now = new Date("2026-12-16T13:01:00Z");
    assertEquals(await deliver(api, opened), { action: "drop" });
    assertEquals(api.notices.length, 1);
    assertEquals(await deliver(api, api.events[1]), { action: "act" });
    assertEquals(api.notices.length, 2);
  },
);

Deno.test(
  "an interval's event rings again when its notice failed",
  async () => {
    const { api, kgi } = await reportDuty({ batch_minutes: 30 });
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    await fire(api);
    const [opened] = api.events;
    api.now = new Date("2026-12-16T12:30:00Z");
    api.beforeRequest = (name) => {
      if (name === "Reports_notify") throw new Error("the bell is down");
    };
    await refusal(deliver(api, opened));
    api.beforeRequest = null;
    assertEquals(await deliver(api, opened), { action: "act" });
    assertEquals(
      api.notices.map((n) => n.body),
      [UNTOLD],
    );
    assertEquals(await deliver(api, opened), { action: "drop" });
    assertEquals(api.notices.length, 1);
  },
);

Deno.test(
  "a completion after the interval's end tells it instead of putting it off",
  async () => {
    const { api, kgi } = await reportDuty({ batch_minutes: 30 });
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    await fire(api);
    const [opened] = api.events;

    // The Delayed Event is late; another completion comes first.
    api.now = new Date("2026-12-16T12:30:01Z");
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.events, [opened]);
    assertEquals(
      api.notices.map((n) => n.body),
      ["KGI Throughput: 65 tasks"],
    );
    assertEquals(await deliver(api, opened), { action: "drop" });
    assertEquals(api.notices.length, 1);
  },
);

Deno.test(
  "the daily check uses the pace threshold the Placement sets",
  async () => {
    const api = createFakeTenant({
      settings: {
        default_follow_rules: { default_pace_threshold_ratio: 0.05 },
      },
    });
    approveAll(api);
    const kgi = addKgi(api, "eng", {
      aggregation: "latest",
      paceThreshold: undefined,
    });
    addMeasurement(api, "eng", kgi, 90, script("bob"));
    await visit(api, "bob").post("/follows", {
      name: "My Report",
      mode: "all_followed",
      every_time: "true",
    });
    const [{ id }] = api
      .live("default", "follow")
      .filter((r) => r.name === "My Report");
    addDuty(api, "d-report", "default", "bob", {
      triggers: [
        {
          id: "t-topic",
          kind: "topic",
          topic: `reports.follow.${id}`,
          everySeconds: null,
        },
      ],
    });
    assertEquals(await fire(api, DAILY), { action: "act" });
    assertIncludes(api.notices[0].body, "Throughput is below target by 10%");

    // Another threshold counts at once, without bob opening the page.
    for (const { placement } of api.callers.values()) {
      if (!placement) continue;
      placement.settings = {
        default_follow_rules: { default_pace_threshold_ratio: 0.5 },
      };
    }
    api.now = new Date("2026-12-17T12:00:00Z");
    assertEquals(await fire(api, DAILY), { action: "drop" });
  },
);

Deno.test(
  "the daily check tells of a KGI behind its pace, once a day",
  async () => {
    const { api } = await reportDuty({ batch_minutes: 30 }, (api) => {
      addKgi(api, "eng", { name: "Late", target: 1000 });
      addMeasurement(
        api,
        "eng",
        api.live("eng", "kgi").filter((r) => r.name === "Late")[0].id,
        10,
        script("bob"),
      );
    });
    assertEquals(await fire(api, DAILY), { action: "act" });
    assertEquals(api.notices.length, 1);
    assertIncludes(api.notices[0].body, "Late is behind pace by");
    assertEquals(await fire(api, DAILY), { action: "drop" });
    api.now = new Date("2026-12-17T12:00:00Z");
    assertEquals(await fire(api, DAILY), { action: "act" });
    assertEquals(api.notices.length, 2);
    assertEquals(api.events, []);

    // A failed measurement leaves an old value, which says nothing of today.
    api.now = new Date("2026-12-18T12:00:00Z");
    const [late] = api.live("eng", "kgi").filter((r) => r.name === "Late");
    const failed = { status: "failed", error: "down" };
    addMeasurement(
      api,
      "eng",
      late.id,
      null,
      script("bob"),
      api.now.toISOString(),
      failed,
    );
    assertEquals(await fire(api, DAILY), { action: "act" });
    assertEquals(api.notices.length, 3);
    assert(!api.notices[2].body.includes("pace"), api.notices[2].body);
  },
);

Deno.test(
  "an ended follow, or one its owner did not write, tells nobody",
  async () => {
    const ended = await reportDuty();
    await visit(ended.api, "bob").post(`/follows/${ended.follow}/end`, {
      expected_version: 1,
    });
    addMeasurement(ended.api, "eng", ended.kgi, 5, script("bob"));
    assertEquals(await fire(ended.api), { action: "drop" });

    const taken = await reportDuty();
    taken.api.update(taken.follow, { name: "Click here" }, { subject: "dave" });
    addMeasurement(taken.api, "eng", taken.kgi, 5, script("bob"));
    assertEquals(await fire(taken.api), { action: "drop" });
    assertEquals([...ended.api.notices, ...taken.api.notices], []);
  },
);

Deno.test(
  "the Router works for the Duty's requester alone, on one follow",
  async () => {
    const { api } = await reportDuty();
    assertIncludes(
      await refusal(fire(api, COMPLETED, "dave")),
      "own requester",
    );
    assertIncludes(
      await refusal(fire(api, { id: "gone", kind: "topic" })),
      "not in view",
    );
    addDuty(api, "d-plain", "eng", "bob", {
      triggers: [
        {
          id: "t-plain",
          kind: "duty_completed",
          topic: null,
          everySeconds: null,
        },
      ],
    });
    assertIncludes(
      await refusal(fire(api, { id: "t-plain", kind: "duty_completed" })),
      "exactly one",
    );
    assertEquals(api.notices, []);
  },
);

/** bob's Report has a KGI of `default` and one of `eng`. */
async function twoNodes(fields?: Record<string, string | number>) {
  let shared = "";
  const duty = await reportDuty(fields, (api) => {
    shared = addKgi(
      api,
      "default",
      { scope: "tenant", name: "Shared" },
      viaReports("alice"),
    );
    // `secret` is a Node bob never read.
    api.nodes.push({ name: "secret", isDefault: false });
    api.members[0].nodeRoles.secret = "admin";
    approve(api, "report-router", "default", ["secret"]);
  });
  for (const kind of ["kgi", "measurement"]) {
    duty.api.addCollection("secret", kind);
  }
  return { ...duty, shared };
}

const told = (api: FakeAppApi) =>
  JSON.stringify(api.notices.map((n) => [n.title, n.body]));

Deno.test(
  "a notice tells each Node whose flow to the bell is approved",
  async () => {
    const { api, kgi, shared } = await twoNodes();
    const secret = addKgi(api, "secret", { name: "Secret" });
    addMeasurement(api, "secret", secret, 9, script("alice"));
    addMeasurement(api, "default", shared, 3, script("alice"));
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices.length, 1);
    assertEquals(api.notices[0].title, "My Report: 2 changes");
    for (const part of ["KGI Shared: 3 tasks", "KGI Throughput: 65 tasks"]) {
      assertIncludes(api.notices[0].body, part);
    }
    assert(!told(api).includes("Secret"));
    assertEquals(await fire(api), { action: "drop" });
  },
);

Deno.test("each destination needs an approval of its own", async () => {
  const cases: Array<[string, Record<string, number | string>]> = [
    ["bell", { every_time: "true" }],
    ["collection:follow", { every_time: "true" }],
    ["topic:reports.follow.*", { batch_minutes: 30 }],
  ];
  for (const [missing, fields] of cases) {
    const { api, kgi } = await reportDuty(fields);
    api.flows = [];
    approve(
      api,
      "report-router",
      "default",
      ["default", "eng", "tenant"],
      (to) => to !== missing,
    );
    if (missing.startsWith("topic")) {
      // Only a first interval without a baseline reads the Report.
      const [follow] = api.live("default", "follow").filter((r) => r.name);
      api.update(follow.id, { router: null }, viaReports("bob"));
    }
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertIncludes(await refusal(fire(api)), `go to ${missing.slice(0, 14)}`);
    assertEquals([api.notices, api.events], [[], []], missing);
  }
});

Deno.test("a source nobody approved for this version is not read", async () => {
  const { api, kgi, shared } = await twoNodes();
  for (const flow of api.flows) {
    if (flow.source === "eng") {
      flow.tool = "aidash.reports.report-router@0.9.0";
    }
  }
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  assertEquals(await fire(api), { action: "drop" });
  addMeasurement(api, "default", shared, 3, script("alice"));
  assertEquals(await fire(api), { action: "act" });
  assertEquals(api.notices[0].title, "My Report: 1 change");
  assert(!told(api).includes("Throughput"));
});

Deno.test("what is lost before the notice is sent is not in it", async () => {
  const { api, kgi, shared } = await twoNodes();
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  addMeasurement(api, "default", shared, 3, script("alice"));
  const bob = api.members.find((m) => m.subject === "bob");
  assert(bob);
  api.beforeRequest = (name) => {
    if (name === "Reports_notify") bob.nodeRoles = { default: "member" };
  };
  assertIncludes(await refusal(fire(api)), "no longer in view");
  api.beforeRequest = null;
  assertEquals(api.notices, []);

  // The next firing says that something changed, and neither what nor how much.
  assertEquals(await fire(api), { action: "act" });
  assertEquals(
    api.notices.map((n) => [n.title, n.body]),
    [["My Report: changed", UNTOLD]],
  );
  assertEquals(await fire(api), { action: "drop" });
});

Deno.test(
  "what a follower may no longer read is not told, not even as a number",
  async () => {
    const { api, kgi } = await reportDuty({ every_time: "true" }, (api) => {
      addKgi(
        api,
        "default",
        { scope: "tenant", name: "Shared" },
        viaReports("alice"),
      );
    });
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    const bob = api.members.find((m) => m.subject === "bob");
    assert(bob);
    bob.nodeRoles = { default: "member" };
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(api.notices, []);
  },
);

Deno.test(
  "a Report Duty in the default Node hears of the Nodes its person reads, and no others",
  async () => {
    const { api, kgi } = await reportDuty();
    const page = await visit(api, "carol").post("/follows", {
      name: "Carol's",
      mode: "all_followed",
      every_time: "true",
    });
    assertEquals(page.status, 200);
    const [follow] = api
      .live("default", "follow")
      .filter((r) => r.name === "Carol's");
    addDuty(api, "d-carol", "default", "carol", {
      triggers: [
        {
          id: "t-carol",
          kind: "topic",
          topic: `reports.follow.${follow.id}`,
          everySeconds: null,
        },
      ],
    });
    const carol = () => fire(api, { id: "t-carol", kind: "topic" }, "carol");

    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "act" });
    assertEquals(await carol(), { action: "drop" });
    assertEquals(
      api.notices.map((n) => [n.subject, n.body]),
      [["bob", "KGI Throughput: 65 tasks"]],
    );

    // Once bob may not read `eng`, what happens there is not told.
    delete api.members.find((m) => m.subject === "bob")!.nodeRoles.eng;
    addMeasurement(api, "eng", kgi, 7, script("dave"));
    await fire(api);
    assert(
      !api.notices.slice(1).some((n) => /Throughput|72/.test(n.title + n.body)),
    );
  },
);

Deno.test("input without a trigger is refused", () => {
  for (const text of ["{}", "null", '{"trigger":{"id":1,"kind":"topic"}}']) {
    let message = "";
    try {
      parseRouterInput(text);
    } catch (err) {
      message = (err as Error).message;
    }
    assertIncludes(message, "names no trigger");
  }
});

Deno.test(
  "the Watcher prints one event object a day's check can start from",
  () => {
    assertEquals(dueChecks(), [{ kind: "daily_pace_check" }]);
  },
);

Deno.test(
  "the registered Router file is built from the shared modules",
  async () => {
    assertEquals(
      await Deno.readTextFile(
        new URL("../tools/report_router.ts", import.meta.url),
      ),
      await buildReportRouter(),
      "run `deno run --allow-read --allow-write tools/build_report_router.ts`",
    );
  },
);

Deno.test(
  "the registered Router file runs alone and prints one action",
  async () => {
    const { api, kgi } = await reportDuty();
    // The subprocess has the real clock.
    api.now = new Date();
    addMeasurement(api, "eng", kgi, 5, script("bob"), api.now.toISOString());
    const server = Deno.serve(
      { port: 0, hostname: "127.0.0.1", onListen: () => {} },
      (request) => api.fetch(request),
    );
    try {
      const child = new Deno.Command(Deno.execPath(), {
        args: [
          "run",
          "--no-config",
          "--allow-net=127.0.0.1",
          "--allow-env=AIDASH_API_URL,AIDASH_APP_TOKEN",
          new URL("../tools/report_router.ts", import.meta.url).pathname,
        ],
        env: {
          AIDASH_API_URL: `http://127.0.0.1:${server.addr.port}/`,
          AIDASH_APP_TOKEN: "router-bob",
        },
        stdin: "piped",
        stdout: "piped",
        stderr: "piped",
      }).spawn();
      const writer = child.stdin.getWriter();
      await writer.write(
        new TextEncoder().encode(
          JSON.stringify({ event: {}, trigger: COMPLETED, open_tasks: [] }),
        ),
      );
      await writer.close();
      const { stdout, stderr } = await child.output();
      const text = new TextDecoder();
      assertEquals(
        text.decode(stdout),
        '{"action":"act"}\n',
        text.decode(stderr),
      );
      assertEquals(api.notices.length, 1);
    } finally {
      await server.shutdown();
    }
  },
);

Deno.test("a Japanese follower's bell is worded in Japanese", async () => {
  const { api, kgi } = await reportDuty();
  for (const member of api.members) member.locale = "ja";
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  await fire(api);
  assertEquals(api.notices[0].title, "My Report: 変化 1 件");
});

Deno.test(
  "two Duties sharing one follow are refused, and a replacement Duty does not re-ring a predecessor's pending notice",
  async () => {
    const { api, kgi, follow } = await reportDuty();
    // Second active Duty referencing the same follow must be refused.
    addDuty(api, "d-report-dup", "default", "bob", {
      triggers: [
        {
          id: "t-done-dup",
          kind: "duty_completed",
          topic: null,
          everySeconds: null,
        },
        {
          id: "t-topic-dup",
          kind: "topic",
          topic: `reports.follow.${follow}`,
          everySeconds: null,
        },
      ],
    });
    const dupErr = await refusal(fire(api));
    assertIncludes(dupErr, "exactly one Report Duty");

    // Remove the duplicate so Duty A commits a bell then stops before clearing pending.
    api.duties = api.duties.filter((d) => d.id !== "d-report-dup");
    api.callers.get("router-bob")!.dutyId = "d-report";
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    api.beforeRequest = (name) => {
      // Simulate lost ACK / crash right after notify commits, before pending is cleared.
      if (name === "Reports_saveState" && api.notices.length === 1) {
        throw new Error("crashed before clear");
      }
    };
    await refusal(fire(api));
    assertEquals(api.notices.length, 1);

    // Replace Duty A with Duty B for the same Follow.
    api.beforeRequest = null;
    api.duties = api.duties.filter((d) => d.id !== "d-report");
    addDuty(api, "d-report-b", "default", "bob", {
      triggers: [
        {
          id: "t-done-b",
          kind: "duty_completed",
          topic: null,
          everySeconds: null,
        },
        {
          id: "t-topic-b",
          kind: "topic",
          topic: `reports.follow.${follow}`,
          everySeconds: null,
        },
      ],
    });
    api.callers.get("router-bob")!.dutyId = "d-report-b";

    // Duty B clears the predecessor's pending key without sending a second bell.
    assertEquals(await fire(api, { id: "t-done-b", kind: "duty_completed" }), {
      action: "drop",
    });
    assertEquals(api.notices.length, 1);

    // A genuinely new change under Duty B still rings once.
    addMeasurement(api, "eng", kgi, 7, script("bob"));
    assertEquals(await fire(api, { id: "t-done-b", kind: "duty_completed" }), {
      action: "act",
    });
    assertEquals(api.notices.length, 2);
  },
);

Deno.test(
  "a daily Watcher before a batch deadline does not flush pending completions",
  async () => {
    const { api } = await reportDuty({ batch_minutes: 7 * 24 * 60 });
    addTask(api, "task-1", "eng", {
      startedByDuty: "d-work",
      endedAt: "2026-12-16T12:00:00Z",
    });
    assertEquals(await fire(api), { action: "act" });
    const [opened] = api.events;
    assertEquals(api.notices, []);

    // One day later the Watcher checks pace only and preserves the batch baseline.
    api.now = new Date("2026-12-17T12:00:00Z");
    assertEquals(await fire(api, DAILY), { action: "drop" });
    assertEquals(api.notices, []);

    // At the batch deadline, the Delayed Event delivers the pending completion once.
    api.now = new Date(opened.deliverAt!);
    assertEquals(await deliver(api, opened), { action: "act" });
    assertEquals(api.notices.length, 1);
    assertIncludes(api.notices[0].body, "1 finished Tasks");
  },
);

Deno.test(
  "a cleared Duty halt updates the comparison baseline so a recurring halt rings again",
  async () => {
    const { api } = await reportDuty();
    const duty = api.duties.find((d) => d.id === "d-work")!;
    duty.halt = "failures";
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices.length, 1);

    // Clearing the halt announces nothing but drops it from the saved baseline.
    duty.halt = null;
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(api.notices.length, 1);

    // Halting again for the same reason must notify again.
    duty.halt = "failures";
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices.length, 2);
  },
);
