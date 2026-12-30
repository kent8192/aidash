import assert from "node:assert/strict";
import { test } from "node:test";
import {
  axisFor,
  lonely,
  missingBefore,
  namedColumns,
  orderAlerts,
  orderFailures,
} from "../../src/monitoring/model.ts";
import { answer, newWorld, signInAs } from "../../tests/workspace-server.ts";
import { watchedTask } from "../../tests/watched-task.ts";
import {
  member,
  minutes,
  NOW,
  secondRun,
  sharedId,
  taskId,
  thirdRun,
} from "../../tests/workspace-data.ts";

test("a tool that fails more often comes first", () => {
  const tool = (tool_name, failed_calls, total_calls) => ({
    tool_name,
    failed_calls,
    total_calls,
    failure_rate: failed_calls / total_calls,
    latest_failed_run: null,
  });
  const given = [
    tool("quiet", 0, 4),
    tool("busy", 5, 10),
    tool("rare", 1, 2),
    tool("worst", 2, 2),
    tool("idle", 0, 9),
  ];
  assert.deepEqual(
    orderFailures(given).map(({ tool_name }) => tool_name),
    ["worst", "busy", "rare", "idle", "quiet"],
  );
  assert.equal(given[0].tool_name, "quiet");
});

test("what somebody has seen already comes last", () => {
  const alerts = [
    { id: "a", acknowledged: true },
    { id: "b", acknowledged: false },
    { id: "c", acknowledged: false },
  ];
  assert.deepEqual(
    orderAlerts(alerts).map(({ id }) => id),
    ["b", "c", "a"],
  );
});

test("the chart says where its states are not complete", () => {
  const from = (transitions_recorded_from) =>
    missingBefore({
      generated_at: minutes(0),
      window_minutes: 360,
      transitions_recorded_from,
    });
  assert.equal(from(null), "never");
  assert.deepEqual(from(minutes(-90)), { since: minutes(-90) });
  assert.equal(from(minutes(-360)), null);
  assert.equal(from(minutes(-5000)), null);
});

test("an axis starts at zero, ends round and never without a height", () => {
  assert.deepEqual(axisFor(0, false).ticks[0], 0);
  assert.ok(axisFor(0, true).top > 0);
  for (const highest of [1, 3, 7, 96_000, 0.004]) {
    const { top, ticks } = axisFor(highest, false);
    assert.ok(top >= highest, String(highest));
    assert.ok(ticks.length >= 2 && ticks.length <= 7, String(highest));
  }
  // Nobody ever saw half a Run.
  for (const highest of [1, 2, 3])
    assert.ok(axisFor(highest, true).ticks.every(Number.isInteger));
});

test("the names of the columns are round times with room between", () => {
  const buckets = (count, width) =>
    Array.from({ length: count }, (_, at) => ({
      bucket_start: minutes((at - count) * width),
      bucket_end: minutes((at + 1 - count) * width),
    }));
  assert.deepEqual(namedColumns([], 10, 60), []);
  assert.deepEqual(namedColumns(buckets(36, 10), 0, 60), []);
  for (const [count, width, column, stride] of [
    [36, 10, 30, 20],
    [36, 10, 9, 120],
    [30, 2, 37, 10],
    [30, 2, 11, 20],
    [48, 30, 23, 120],
  ]) {
    const given = buckets(count, width);
    const named = namedColumns(given, column, 60);
    assert.ok(named.length > 1);
    for (const at of named) {
      const start = new Date(given[at].bucket_start);
      const minute = start.getHours() * 60 + start.getMinutes();
      assert.equal(minute % stride, 0, `${width} at ${column}`);
      assert.ok((at + 0.5) * column + 30 <= count * column);
    }
    for (const [index, at] of named.slice(1).entries())
      assert.equal((at - named[index]) * width, stride);
  }
});

test("a value with nothing around it is marked", () => {
  assert.deepEqual(lonely([1, null, 2, 3, null, 4]), [0, 5]);
  assert.deepEqual(lonely([null, null]), []);
});

/** What the server in memory says, which the UI tests rely on. */
const read = (world, window) =>
  JSON.parse(
    answer(world, {
      method: "GET",
      url: `/api/workspaces/${sharedId}/monitoring?window_minutes=${window}`,
      headers: {},
      bytes: null,
    }).reply.body,
  );

test("every window comes in periods of equal length up to now", () => {
  const world = newWorld();
  watchedTask(world);
  for (const [window, width, count] of [
    [60, 2, 30],
    [360, 10, 36],
    [1440, 30, 48],
  ]) {
    const monitoring = read(world, window);
    assert.equal(monitoring.bucket_minutes, width);
    for (const series of ["state_series", "reply_latency_series"]) {
      const buckets = monitoring[series];
      assert.equal(buckets.length, count);
      assert.equal(Date.parse(buckets.at(-1).bucket_end), NOW);
      for (const { bucket_start, bucket_end } of buckets)
        assert.equal(
          Date.parse(bucket_end) - Date.parse(bucket_start),
          width * 60_000,
        );
    }
  }
  const { reply_latency_series, alerts } = read(world, 360);
  const slowest = reply_latency_series.reduce((left, right) =>
    (right.p95_ms ?? 0) > (left.p95_ms ?? 0) ? right : left,
  );
  assert.equal(slowest.slowest_run.run_id, thirdRun);
  assert.equal(slowest.slowest_run.task_id, taskId);
  assert.ok(reply_latency_series.some(({ p50_ms }) => p50_ms === null));
  assert.deepEqual(alerts.map(({ run_id }) => run_id).slice(0, 2), [
    thirdRun,
    secondRun,
  ]);
});

test("a Member sees the alerts of others and may not act on them", () => {
  const world = newWorld();
  watchedTask(world);
  signInAs(world, member);
  const { alerts } = read(world, 360);
  assert.equal(alerts.length, 3);
  assert.ok(alerts.every(({ may_act }) => !may_act));
});
