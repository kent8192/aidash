import assert from "node:assert/strict";
import { test } from "node:test";
import {
  destinationOf,
  keyOf,
  newItems,
  orderInbox,
  titleOf,
} from "../../src/inbox/model.ts";
import {
  minutes,
  sharedId,
  sharedTenant,
  taskId,
  uuid,
} from "../../tests/workspace-data.ts";

const item = (given = {}) => ({
  id: uuid(700),
  kind: "consent",
  tenant_id: sharedTenant,
  workspace_id: sharedId,
  task_id: taskId,
  task_title: "Compare three papers",
  run_id: null,
  alert_kind: null,
  summary: "issues.create",
  created_at: minutes(-5),
  ...given,
});

test("what has waited longest comes first", () => {
  const [old, recent] = [-50, -5].map((offset) =>
    item({ created_at: minutes(offset) }),
  );
  assert.deepEqual(orderInbox([recent, old]), [old, recent]);
  assert.equal(titleOf(item()), "Compare three papers");
  assert.equal(titleOf(item({ task_title: null })), "issues.create");
});

test("only what comes later is news, and each thing is so once", () => {
  const first = item();
  const again = item({ kind: "limit_reached" });
  assert.deepEqual(newItems(null, [first]), []);
  const known = new Set([first].map(keyOf));
  assert.deepEqual(newItems(known, [first]), []);
  // One thing can wait for a second reason.
  assert.deepEqual(newItems(known, [first, again]), [again]);
});

test("a row leads to the exact thing that waits", () => {
  const task = { ws: sharedId, task: taskId };
  assert.deepEqual(destinationOf(item()), {
    to: "/w/$ws/tasks/$task",
    params: task,
    search: { card: uuid(700) },
  });
  // An alert is about a Run, whose execution history says what happened.
  assert.deepEqual(
    destinationOf(
      item({ kind: "run_alert", run_id: uuid(31), alert_kind: "run_stalled" }),
    ),
    {
      to: "/w/$ws/tasks/$task",
      params: task,
      search: { view: "activity", run: uuid(31) },
    },
  );
  const loose = { task_id: null, task_title: null };
  assert.deepEqual(
    destinationOf(item({ ...loose, kind: "duty_attention", id: uuid(1200) })),
    {
      to: "/w/$ws/duties",
      params: { ws: sharedId },
      search: { duty: uuid(1200) },
    },
  );
  assert.deepEqual(
    destinationOf(
      item({
        ...loose,
        workspace_id: null,
        kind: "connection_reconnect",
        id: uuid(40),
      }),
    ),
    {
      to: "/t/$tenant/registry",
      params: { tenant: sharedTenant },
      search: { kind: "connections", item: uuid(40) },
    },
  );
  for (const kind of ["image_approval", "image_attention"]) {
    assert.deepEqual(
      destinationOf(
        item({
          ...loose,
          workspace_id: null,
          kind,
          id: uuid(41),
        }),
      ),
      {
        to: "/t/$tenant/registry",
        params: { tenant: sharedTenant },
        search: { kind: "images", item: uuid(41) },
      },
    );
  }
});
