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
  assert,
  assertEquals,
  assertIncludes,
  visit,
} from "./support/harness.ts";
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

const COMPLETED = { id: "t-done", kind: "duty_completed" };
const DELIVERED = { id: "t-topic", kind: "topic" };
// A Watcher has no Trigger of its own, so its events carry the Duty's id.
const DAILY = { id: "d-report", kind: "watcher" };

function fire(
  api: FakeAppApi,
  trigger: RouterInput["trigger"] = COMPLETED,
  subject = "bob",
): Promise<RouterAction> {
  return routeReport(
    parseRouterInput(
      JSON.stringify({ event: { task_id: "x" }, trigger, open_tasks: [] }),
    ),
    appApi(api, `router-${subject}`),
    new Date(api.now),
  );
}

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
    api.update(follow, { router: { seen: ["0:0"] } }, { subject: "dave" });
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(api.notices, []);
    addMeasurement(api, "eng", kgi, 1, script("bob"));
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices.length, 1);
  },
);

Deno.test(
  "what a follow remembers cannot be guessed by those who may not read it",
  async () => {
    const { api, kgi, follow } = await reportDuty();
    const { router } = api.latest(api.record(follow)).data as unknown as {
      router: { seen: string[] };
    };
    const hash = async (text: string) =>
      [
        ...new Uint8Array(
          await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text)),
        ).slice(0, 8),
      ]
        .map((byte) => byte.toString(16).padStart(2, "0"))
        .join("");
    const keys = router.seen.map((entry) => entry.split(":")[0]);
    // Knowing the KGI's ID is not enough: the hash needs an ID only `eng` shows.
    const secret = api.collection("eng", "kgi").id;
    assert(keys.includes(await hash(`${secret}\nkgi:${kgi}`)));
    assert(!keys.includes(await hash(`\nkgi:${kgi}`)));
    assert(!JSON.stringify(api.record(follow)).includes(secret));
  },
);

Deno.test(
  "a Node that Reports is not set up in is left out of notices, and the page says so",
  async () => {
    const { api } = await reportDuty({ every_time: "true" }, (api) => {
      api.collections = api.collections.filter(
        (c) => c.node !== "eng" || c.name !== "kgi",
      );
    });
    addTask(api, "1", "eng", {
      startedByDuty: "d-work",
      endedAt: "2026-12-16T11:00:00Z",
    });
    assertEquals(await fire(api), { action: "drop" });
    const { html } = await visit(api, "bob").get("/view");
    assertIncludes(html, "Notices leave out its Duties until it is.");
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

Deno.test("a notice that failed is counted in the next one", async () => {
  const { api, kgi } = await reportDuty();
  addMeasurement(api, "eng", kgi, 5, script("bob"));
  api.beforeRequest = (name) => {
    if (name === "Reports_notify") throw new Error("the bell is down");
  };
  await refusal(fire(api));
  api.beforeRequest = null;
  assertEquals(await fire(api), { action: "act" });
  assertEquals(api.notices[0].title, "My Report: 1 change");
  assertEquals(api.notices[0].body, "1 from an earlier check");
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
      payload: { follow_id: follow },
      key: `reports-batch-${follow}`,
      deliverAt: "2026-12-16T12:30:00.000Z",
    };
    assertEquals(api.events, [opened]);

    api.now = new Date("2026-12-16T12:20:00Z");
    addMeasurement(api, "eng", kgi, 5, script("bob"));
    assertEquals(await fire(api), { action: "drop" });
    assertEquals(api.events, [opened]);
    assertEquals(api.notices, []);

    api.now = new Date("2026-12-16T12:30:00Z");
    assertEquals(await fire(api, DELIVERED), { action: "act" });
    assertEquals(
      api.notices.map((n) => n.body),
      ["KGI Throughput: 70 tasks"],
    );
    // The same delivery again has nothing left to tell.
    assertEquals(await fire(api, DELIVERED), { action: "drop" });

    // The next completion opens the next interval.
    api.now = new Date("2026-12-16T12:31:00Z");
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.events[0].deliverAt, "2026-12-16T13:01:00.000Z");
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
    assertEquals(await fire(api, DELIVERED), { action: "drop" });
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

    // Another threshold since then counts from the next time bob looks.
    const viewer = api.callers.get("viewer-bob");
    assert(viewer?.placement);
    viewer.placement.settings = {
      default_follow_rules: { default_pace_threshold_ratio: 0.5 },
    };
    await visit(api, "bob").post("/open");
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

Deno.test(
  "what a follower may no longer read is not named in a notice",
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
    assertEquals(await fire(api), { action: "act" });
    assertEquals(api.notices[0].body, "2 no longer in your Report");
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
