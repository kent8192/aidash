import { test } from "node:test";
import assert from "node:assert/strict";
import {
  clockSummary,
  definitionOf,
  emptyForm,
  formOf,
  formProblems,
  haltText,
  patchOf,
  dutyActions,
  quietCompletion,
  dutyNoticeEntries,
  eventLabel,
  fetchContiguousTail,
  formatWaitingDuration,
  mergeEventPages,
  oldestLoadedSeq,
  redeliverBlockReason,
  tailRefreshPlan,
  targetLabel,
  tickLabel,
  triggerAllowsWhileBusy,
  triggerSummary,
} from "../src/duties-model.ts";

function filled() {
  return {
    ...emptyForm("Asia/Tokyo"),
    title: " Daily report ",
    mission: "Summarize yesterday.",
    procedure: "1. Read every merged pull request.",
    agentId: "reporter",
    agentVersion: "1.0.0",
  };
}

test("a filled form becomes the registration body, defaulting to the person's mode and three failures", () => {
  const body = definitionOf(filled());
  assert.deepEqual(body, {
    title: "Daily report",
    mission: "Summarize yesterday.",
    procedure: "1. Read every merged pull request.",
    agent: { id: "reporter", version: "1.0.0" },
    trigger: {
      kind: "cron",
      expression: "0 9 * * 1-5",
      time_zone: "Asia/Tokyo",
    },
    max_lateness_seconds: 3600,
    pause_after_failures: 3,
  });
});

test("an interval, a chosen mode and never pausing reach the body", () => {
  const body = definitionOf({
    ...filled(),
    timing: "interval",
    everyMinutes: "120",
    approvalMode: "dont_ask",
    pauseAfterFailures: "0",
  });
  assert.deepEqual(body.trigger, { kind: "interval", every_seconds: 7200 });
  assert.equal(body.approval_mode, "dont_ask");
  assert.equal(body.pause_after_failures, 0);
});

test("a Duty without a time trigger sends none and an edit removes it", () => {
  const form = { ...filled(), timing: "none" };
  assert.equal("trigger" in definitionOf(form), false);
  assert.deepEqual(patchOf(form).trigger, { kind: "none" });
});

test("an edit names the person's default mode explicitly", () => {
  assert.equal(patchOf(filled()).approval_mode, "default");
  assert.equal(
    patchOf({ ...filled(), approvalMode: "auto" }).approval_mode,
    "auto",
  );
});

test("the form refuses what the browser can tell is wrong", () => {
  assert.deepEqual(formProblems(filled()), []);
  assert.deepEqual(
    formProblems({ ...emptyForm("UTC"), expression: "0 9 * *" }),
    ["title", "mission", "agent", "expression"],
  );
  // Any interval of a minute or more is fine: there is no minimum (#1012).
  assert.deepEqual(
    formProblems({ ...filled(), timing: "interval", everyMinutes: "1" }),
    [],
  );
  assert.deepEqual(
    formProblems({ ...filled(), timing: "interval", everyMinutes: "0" }),
    ["interval"],
  );
  assert.deepEqual(formProblems({ ...filled(), maxLatenessMinutes: "0" }), [
    "lateness",
  ]);
  assert.deepEqual(formProblems({ ...filled(), pauseAfterFailures: "-1" }), [
    "failures",
  ]);
});

test("a Duty sends exactly the target it names", () => {
  const form = {
    ...filled(),
    playbook: "books@1.0.0",
    goal: "Every shelf is full.",
  };
  const targets = (body) =>
    Object.fromEntries(
      ["agent", "playbook", "conductor"]
        .filter((name) => name in body)
        .map((name) => [name, body[name]]),
    );
  const expected = {
    agent: { agent: { id: "reporter", version: "1.0.0" } },
    playbook: { playbook: { id: "books", version: "1.0.0" } },
    conductor: { conductor: true },
  };
  for (const [target, named] of Object.entries(expected)) {
    assert.deepEqual(targets(definitionOf({ ...form, target })), named);
    assert.deepEqual(targets(patchOf({ ...form, target })), named);
  }
  assert.equal(targetLabel(expected.agent), "Agent: reporter@1.0.0");
  assert.equal(targetLabel(expected.playbook), "Playbook: books@1.0.0");
  assert.equal(targetLabel(expected.conductor), "Conductor");
});

test("a Playbook needs choosing and the Conductor needs a Goal", () => {
  const blank = { ...filled(), agentId: "", agentVersion: "" };
  assert.deepEqual(formProblems({ ...blank, target: "playbook" }), [
    "playbook",
  ]);
  assert.deepEqual(formProblems({ ...blank, target: "conductor" }), ["goal"]);
  assert.deepEqual(
    formProblems({ ...blank, target: "conductor", goal: "Done." }),
    [],
  );
});

test("a stored Duty without an Agent opens in the form with its target", () => {
  const duty = {
    title: "Stock",
    mission: "Keep the shelves stocked.",
    procedure: "",
    goal: "Every shelf is full.",
    trigger: null,
    approval_mode: null,
    max_lateness_seconds: 600,
    pause_after_failures: 3,
  };
  const conducted = formOf({ ...duty, agent: null, conductor: true });
  assert.equal(conducted.target, "conductor");
  assert.deepEqual(formProblems(conducted), []);
  const playbook = formOf({
    ...duty,
    agent: null,
    playbook: { id: "books", version: "1.0.0" },
  });
  assert.equal(playbook.target, "playbook");
  assert.equal(playbook.playbook, "books@1.0.0");
});

test("a stored Duty round-trips through the form", () => {
  const duty = {
    title: "Weekly",
    completion_review: false,
    mission: "Check dependencies.",
    procedure: "",
    agent: { id: "reporter", version: "1.2.0" },
    trigger: { kind: "interval", every_seconds: 86400 },
    approval_mode: null,
    max_lateness_seconds: 600,
    pause_after_failures: 3,
  };
  const form = formOf(duty);
  assert.equal(definitionOf(form).completion_review, false);
  assert.equal(
    patchOf({ ...form, completionReview: null }, duty).completion_review,
    null,
  );
  assert.equal(
    patchOf({ ...form, completionReview: true }, duty).completion_review,
    true,
  );
  assert.equal(form.everyMinutes, "1440");
  assert.equal(form.approvalMode, "default");
  assert.deepEqual(definitionOf(form).trigger, duty.trigger);
  assert.equal(triggerSummary(duty.trigger, false), "every 1 d");
  assert.equal(triggerSummary(duty.trigger, true), "1日ごと");
});

test("saving a Duty kept in seconds does not round its timing", () => {
  const duty = {
    title: "Probe",
    mission: "Check the probe.",
    procedure: "",
    agent: { id: "reporter", version: "1.2.0" },
    trigger: { kind: "interval", every_seconds: 930 },
    approval_mode: null,
    max_lateness_seconds: 90,
    pause_after_failures: 3,
  };
  const renamed = { ...formOf(duty), title: "Probe 2" };
  const patch = patchOf(renamed, duty);
  assert.deepEqual(patch.trigger, duty.trigger);
  assert.equal(patch.max_lateness_seconds, 90);
  assert.equal(patch.title, "Probe 2");
  const retimed = patchOf({ ...renamed, everyMinutes: "30" }, duty);
  assert.deepEqual(retimed.trigger, { kind: "interval", every_seconds: 1800 });
});

test("tick labels give the skip reason and who ran it now", () => {
  const tick = {
    status: "skipped",
    reason: "limit: free_usage_exhausted",
    started_by: null,
  };
  assert.equal(tickLabel(tick, false), "skipped (limit)");
  assert.equal(
    tickLabel({ status: "started", reason: null, started_by: "carol" }, false),
    "started · run now by carol",
  );
  assert.equal(
    tickLabel(
      {
        status: "failed",
        reason: "COMPACTION_DECIDER_UNAPPROVED: d@1",
        started_by: null,
      },
      false,
    ),
    "failed (COMPACTION_DECIDER_UNAPPROVED: d@1)",
  );
});

test("stopped Duties become pending bell entries in their own scope", () => {
  const { scope, entries } = dutyNoticeEntries(
    "home",
    {
      stopped: [
        {
          id: "s1",
          thread_id: "w1",
          title: "Weekly",
          requester: "alice",
          halt: "requester_left",
          halted_at: "2026-11-13T00:00:00Z",
          successor: null,
        },
      ],
      scheduled_tasks: [],
    },
    () => "Ops",
    false,
  );
  assert.equal(scope, JSON.stringify(["home", "duties"]));
  assert.equal(entries.length, 1);
  assert.equal(entries[0].kind, "duty_stopped");
  assert.equal(entries[0].target.kind, "duty");
  assert.equal(entries[0].threadTitle, "Ops");
  assert.match(entries[0].detail, /Waiting for a successor/);
});

test("a notices answer without a stopped list yields no entries instead of throwing", () => {
  for (const answer of [[], {}, null]) {
    const { entries } = dutyNoticeEntries("home", answer, () => "", false);
    assert.deepEqual(entries, []);
  }
});

test("only a scheduled Task's completion is quiet", () => {
  assert.equal(quietCompletion("completed", "duty-id"), true);
  assert.equal(quietCompletion("failed", "duty-id"), false);
  assert.equal(quietCompletion("completed", null), false);
  assert.equal(quietCompletion("completed", undefined), false);
});

function row(overrides) {
  return {
    mine: false,
    status: "active",
    may_edit: false,
    may_manage: false,
    may_resume: false,
    ...overrides,
  };
}

test("a row offers only what the viewer may do", () => {
  // The Requester's own active Duty.
  assert.deepEqual(
    dutyActions(row({ mine: true, may_edit: true, may_manage: true })),
    { edit: true, pause: true, resume: null, remove: true },
  );
  // Someone else's, seen through the Thread: nothing to change.
  assert.deepEqual(dutyActions(row({})), {
    edit: false,
    pause: false,
    resume: null,
    remove: false,
  });
  // An administrator pauses and deletes but never resumes it.
  assert.deepEqual(dutyActions(row({ status: "paused", may_manage: true })), {
    edit: false,
    pause: false,
    resume: null,
    remove: true,
  });
  // Waiting for a successor: only the named successor takes it over, then
  // resumes it as its Requester (#991).
  assert.equal(
    dutyActions(row({ status: "stopped", may_take_over: true })).resume,
    "takeOver",
  );
  assert.equal(
    dutyActions(row({ status: "stopped", mine: true, may_resume: false }))
      .resume,
    null,
  );
  // The Requester's own stopped Duty, such as one whose Thread was deleted.
  assert.equal(
    dutyActions(row({ status: "stopped", mine: true, may_resume: true }))
      .resume,
    "resume",
  );
});

test("a stop names the server's reason when it gave one", () => {
  assert.equal(
    haltText(
      "agent_version_unusable",
      "Agent reporter@1.0.0 can no longer be started",
      false,
    ),
    "Stopped: its Agent version can no longer be started (Agent reporter@1.0.0 can no longer be started)",
  );
  assert.equal(haltText("paused", null, false), "Paused");
});

test("a Router and a Watcher reach the registration body and an edit removes them", () => {
  const form = {
    ...filled(),
    routerOn: true,
    routerLanguage: "shell",
    routerSource: 'echo \'{"action":"drop"}\'',
    watcherOn: true,
    watcherLanguage: "python",
    watcherSource: "print('[]')",
    watcherEveryMinutes: "10",
  };
  const body = definitionOf(form);
  assert.deepEqual(body.router, {
    language: "shell",
    source: 'echo \'{"action":"drop"}\'',
  });
  assert.deepEqual(body.watcher, {
    script: { language: "python", source: "print('[]')" },
    every_seconds: 600,
  });
  const cleared = patchOf({ ...form, routerOn: false, watcherOn: false });
  assert.deepEqual(cleared.router, { kind: "none" });
  assert.deepEqual(cleared.watcher, { kind: "none" });
  assert.equal("router" in definitionOf(filled()), false);
});

test("a stored Watcher keeps its exact seconds and its scripts round-trip", () => {
  const duty = {
    title: "Watch CI",
    mission: "Fix failing CI.",
    procedure: "",
    agent: { id: "reporter", version: "1.2.0" },
    trigger: null,
    approval_mode: null,
    max_lateness_seconds: 3600,
    pause_after_failures: 3,
    router: { language: "python", source: "print('{}')" },
    watcher: {
      script: { language: "shell", source: "echo '[]'" },
      every_seconds: 90,
    },
  };
  const form = formOf(duty);
  assert.equal(form.routerOn, true);
  assert.equal(form.watcherSource, "echo '[]'");
  assert.deepEqual(patchOf(form, duty).watcher, duty.watcher);
  const clocked = {
    ...duty,
    watcher: {
      ...duty.watcher,
      cron: { expression: "0 9 * * *", time_zone: "UTC" },
    },
  };
  assert.deepEqual(patchOf(formOf(clocked), clocked).watcher, clocked.watcher);
  assert.deepEqual(patchOf(form, duty).router, duty.router);
});

test("a Duty that names Script tools keeps them through the editor", () => {
  const duty = {
    title: "Watch CI",
    mission: "Fix failing CI.",
    procedure: "",
    agent: { id: "reporter", version: "1.2.0" },
    trigger: null,
    approval_mode: null,
    max_lateness_seconds: 3600,
    pause_after_failures: 3,
    router: null,
    watcher: { every_seconds: 90 },
    router_tool: "route-ci@1.0.0",
    watcher_tool: "poll-ci@2.1.0",
    allowed_script_tools: [],
  };
  const form = formOf(duty);
  assert.deepEqual(formProblems(form), []);
  const patch = patchOf(form, duty);
  assert.deepEqual(patch.router, { kind: "none" });
  assert.equal(patch.router_tool, "route-ci@1.0.0");
  assert.deepEqual(patch.watcher, { every_seconds: 90 });
  assert.equal(patch.watcher_tool, "poll-ci@2.1.0");
  const body = definitionOf(form);
  assert.equal("router" in body, false);
  assert.equal(body.router_tool, "route-ci@1.0.0");
  // Back to code: the named version goes and the listed tools are sent.
  const inline = patchOf(
    {
      ...form,
      routerLanguage: "typescript",
      routerSource: "console.log('{}')",
      allowedScriptTools: " sum@1.0.0 \n\nnormalize@2.0.0",
    },
    duty,
  );
  assert.equal(inline.router.language, "typescript");
  assert.deepEqual(inline.router_tool, { kind: "none" });
  assert.deepEqual(inline.allowed_script_tools, [
    "sum@1.0.0",
    "normalize@2.0.0",
  ]);
});

test("the form takes only exact, distinct Script tool versions", () => {
  const base = { ...filled(), routerOn: true, routerLanguage: "tool" };
  for (const routerTool of ["", "route", "route@latest", "route@^1.0.0"])
    assert.deepEqual(formProblems({ ...base, routerTool }), ["script_tool"]);
  assert.deepEqual(
    formProblems({ ...base, routerTool: "route@1.0.0-rc.1" }),
    [],
  );
  assert.deepEqual(
    formProblems({ ...filled(), allowedScriptTools: "sum@1.0.0\nsum@1.0.0" }),
    ["script_tool"],
  );
});

test("the form refuses empty or oversized scripts and a Watcher interval past a year", () => {
  const base = { ...filled(), routerOn: true, watcherOn: true };
  assert.deepEqual(
    formProblems({ ...base, routerSource: " ", watcherSource: "x" }),
    ["router"],
  );
  assert.deepEqual(
    formProblems({
      ...base,
      routerSource: "x".repeat(64 * 1024 + 1),
      watcherSource: "x",
      watcherEveryMinutes: "0",
    }),
    ["router", "watcher_interval"],
  );
});

test("an event shows the Router's decision", () => {
  const task = {
    id: "e1",
    received_at: "2026-11-19T00:00:00Z",
    outcome: "started",
    reason: null,
    router: { action: "task", title: "Fix CI" },
  };
  assert.equal(
    eventLabel(task, false),
    "started a Task · Router: started a Task (Fix CI)",
  );
  assert.equal(
    eventLabel(
      {
        ...task,
        outcome: "failed",
        router: null,
        reason: "Router: the Router printed nothing",
      },
      false,
    ),
    "failed (Router: the Router printed nothing)",
  );
  assert.equal(
    eventLabel(
      { ...task, outcome: "dropped", router: { action: "drop" } },
      true,
    ),
    "破棄 · ルーター: 破棄",
  );
});

test("a recalled Playbook's halt shows the server's refusal text as it is", () => {
  const refusal = "PLAYBOOK_RECALLED: books@1.0.0: the owner withdrew it";
  assert.equal(haltText("playbook_unusable", refusal, false), refusal);
  assert.equal(haltText("playbook_unusable", refusal, true), refusal);
  assert.match(
    haltText("playbook_unusable", null, false),
    /Playbook version was recalled/,
  );
});

test("watcher while_busy = all and durable intake event labels format cleanly", () => {
  const body = definitionOf({
    ...filled(),
    watcherOn: true,
    watcherSource: "print('[]')",
    watcherWhileBusy: "all",
  });
  assert.equal(body.watcher.while_busy, "all");
  assert.equal("allow_own_events" in body.watcher, false);

  assert.equal(
    eventLabel(
      {
        id: "e-pend",
        received_at: "2026-12-13T00:00:00Z",
        outcome: "pending",
        reason: null,
      },
      false,
    ),
    "pending",
  );
  assert.equal(
    eventLabel(
      {
        id: "e-sup",
        received_at: "2026-12-13T00:00:00Z",
        outcome: "superseded",
        reason: "superseded by e-2",
      },
      false,
    ),
    "superseded (superseded by e-2)",
  );
  assert.equal(
    eventLabel(
      {
        id: "e-flt",
        received_at: "2026-12-13T00:00:00Z",
        outcome: "filtered",
        reason: "no match",
      },
      true,
    ),
    "除外済み (no match)",
  );
});

test("triggerAllowsWhileBusy permits latest_per_key only on topic triggers", () => {
  assert.equal(triggerAllowsWhileBusy("topic", "latest_per_key"), true);
  assert.equal(triggerAllowsWhileBusy("webhook", "latest_per_key"), false);
  assert.equal(
    triggerAllowsWhileBusy("duty_completed", "latest_per_key"),
    false,
  );
  assert.equal(triggerAllowsWhileBusy("node_event", "latest_per_key"), false);
  assert.equal(triggerAllowsWhileBusy("webhook", "all"), true);
  assert.equal(triggerAllowsWhileBusy("node_event", "skip"), true);
});

test("formatWaitingDuration formats EN and JA elapsed waiting spans", () => {
  const now = Date.parse("2026-12-13T12:00:00Z");
  assert.equal(
    formatWaitingDuration("2026-12-13T11:59:15Z", false, now),
    "45s",
  );
  assert.equal(
    formatWaitingDuration("2026-12-13T11:45:00Z", true, now),
    "15分",
  );
  assert.equal(formatWaitingDuration("2026-12-13T10:00:00Z", false, now), "2h");
  assert.equal(formatWaitingDuration("2026-12-11T12:00:00Z", true, now), "2日");
  assert.equal(formatWaitingDuration(null, false, now), "");
});

test("redeliverBlockReason rejects in-flight, depth > 8, and quota-discarded null rows", () => {
  const base = {
    id: "ev-1",
    received_at: "2026-12-13T10:00:00Z",
    outcome: "failed",
    reason: "failed",
    payload: { ok: 1 },
    chain_depth: 0,
  };
  assert.equal(redeliverBlockReason(base), null);
  assert.equal(
    redeliverBlockReason({ ...base, outcome: "pending" }),
    "in_flight",
  );
  assert.equal(
    redeliverBlockReason({ ...base, outcome: "skipped", chain_depth: 9 }),
    "chain_too_deep",
  );
  assert.equal(
    redeliverBlockReason({
      ...base,
      outcome: "skipped",
      payload: null,
      reason: "STORAGE_QUOTA: 40 > 32",
    }),
    "quota_discarded",
  );
  assert.equal(
    redeliverBlockReason({
      ...base,
      outcome: "skipped",
      payload: null,
      reason: "node.read denied",
    }),
    null,
  );
});

test("mergeEventPages and oldestLoadedSeq keep newest snapshot and track pagination cursor", () => {
  const latest = [
    {
      id: "ev-4",
      seq: 4,
      received_at: "2026-12-13T10:04:00Z",
      outcome: "started",
      reason: null,
    },
    {
      id: "ev-3",
      seq: 3,
      received_at: "2026-12-13T10:03:00Z",
      outcome: "pending",
      reason: null,
    },
  ];
  const older = [
    {
      id: "ev-3",
      seq: 3,
      received_at: "2026-12-13T10:03:00Z",
      outcome: "failed",
      reason: "stale",
    },
    {
      id: "ev-1",
      seq: 1,
      received_at: "2026-12-13T10:01:00Z",
      outcome: "failed",
      reason: "old failure",
    },
  ];
  const merged = mergeEventPages(latest, older);
  assert.deepEqual(
    merged.map((e) => [e.id, e.outcome]),
    [
      ["ev-4", "started"],
      ["ev-3", "pending"],
      ["ev-1", "failed"],
    ],
  );
  assert.equal(oldestLoadedSeq(merged), 1);
});

test("tailRefreshPlan requests contiguous tail refresh when new head pushes rows below floor", () => {
  const shiftedHead = [
    {
      id: "ev-52",
      seq: 52,
      received_at: "2026-12-13T10:05:00Z",
      outcome: "started",
      reason: null,
    },
    {
      id: "ev-3",
      seq: 3,
      received_at: "2026-12-13T09:03:00Z",
      outcome: "started",
      reason: null,
    },
  ];
  assert.deepEqual(tailRefreshPlan(shiftedHead, 1), {
    headTopSeq: 52,
    headMinSeq: 3,
    needed: true,
  });
  assert.deepEqual(tailRefreshPlan(shiftedHead, null), {
    headTopSeq: 52,
    headMinSeq: 3,
    needed: false,
  });
  assert.deepEqual(tailRefreshPlan(shiftedHead, 3), {
    headTopSeq: 52,
    headMinSeq: 3,
    needed: false,
  });
});

test("fetchContiguousTail crosses >20 pages after a burst and rejects stuck cursors", async () => {
  const mkPage = (highSeq, count) =>
    Array.from({ length: count }, (_, idx) => {
      const seq = highSeq - idx;
      return {
        id: `ev-${seq}`,
        seq,
        received_at: "2026-12-13T10:00:00Z",
        outcome: "started",
        reason: null,
      };
    });

  // 25 pages below head cursor 1251 down to targetFloorSeq = 1
  let calls = 0;
  const collected = await fetchContiguousTail(1251, 1, async (beforeSeq) => {
    calls += 1;
    const count = Math.min(50, beforeSeq - 1);
    return mkPage(beforeSeq - 1, count);
  });
  assert.equal(calls, 25);
  assert.equal(collected.length, 1250);
  assert.equal(collected[0].seq, 1250);
  assert.equal(collected[collected.length - 1].seq, 1);

  // Stuck / non-advancing cursor throws rather than looping forever
  let stuckCalls = 0;
  await assert.rejects(
    fetchContiguousTail(100, 1, async (beforeSeq) => {
      stuckCalls += 1;
      return mkPage(beforeSeq + 49, 50);
    }),
    /did not advance/,
  );
  assert.equal(stuckCalls, 1);
});

test("a Watcher's clock times are shown in words", () => {
  const cron = (expression) =>
    clockSummary({ expression, time_zone: "UTC" }, true);
  assert.equal(cron("5 * * * *"), "毎時5分 (UTC)");
  assert.equal(cron("0 9 * * *"), "毎日 09:00 (UTC)");
  assert.equal(cron("0 9 * * SUN"), "毎週日曜 09:00 (UTC)");
  assert.equal(cron("30 8 1 * *"), "毎月1日 08:30 (UTC)");
  assert.equal(cron("*/5 9 * * *"), "*/5 9 * * * (UTC)");
  assert.equal(cron("0 9 1 * 1"), "0 9 1 * 1 (UTC)");
  assert.equal(cron("0 9 * 2 *"), "0 9 * 2 * (UTC)");
});
