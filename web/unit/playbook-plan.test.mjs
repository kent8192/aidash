import { test } from "node:test";
import assert from "node:assert/strict";
import {
  departureCount,
  departureStatus,
  departureTask,
  groupDepartures,
  isSeatFilled,
} from "../src/topology/playbook-plan.ts";

const books = { id: "books", version: "1.0.0" };
const consulting = { id: "consulting", version: "2.0.0" };

test("a plan with one Playbook groups departures by Task", () => {
  const plan = {
    use: "adapted",
    items: [{ ...books, name: "Books to Skills" }],
    departures: [
      {
        key: "seat_replaced:write/writer",
        playbook: books,
        description: "The writer seat now recommends reviewer.",
        reason: "The recommended Agent is not approved here.",
      },
      {
        key: "seat_filled:write/checker",
        playbook: books,
        description: "checker filled by researcher.",
        seat: { kind: "agent", ref: "researcher" },
      },
      {
        key: "task_left_out:themes",
        playbook: books,
        description: "Themes will not run.",
        status: "left_out",
      },
    ],
  };
  assert.equal(departureCount(plan), 1);
  const groups = groupDepartures(plan);
  assert.equal(groups.length, 2);
  const write = groups.find((group) => group.task === "write");
  assert.equal(write.playbook.id, "books");
  assert.equal(write.changes.length, 1);
  assert.equal(write.filled.length, 1);
  assert.equal(write.statuses.length, 0);
  assert.equal(isSeatFilled(write.filled[0]), true);
  const themes = groups.find((group) => group.task === "themes");
  assert.equal(themes.statuses.length, 1);
  assert.equal(departureStatus(themes.statuses[0]), "left_out");
  assert.equal(departureTask(themes.statuses[0]), "themes");
});

test("several Playbooks group by Playbook first", () => {
  const plan = {
    use: "as_written",
    items: [
      { ...books, name: "Books to Skills" },
      { ...consulting, name: "Consulting" },
    ],
    departures: [
      {
        key: "task_changed:write",
        playbook: books,
        description: "The deliverable changed.",
        reason: "The books need a different output.",
      },
      {
        key: "seat_removed:review/reader",
        playbook: consulting,
        description: "The reader seat was removed.",
        reason: "One reviewer is enough.",
      },
    ],
  };
  assert.equal(departureCount(plan), 2);
  const groups = groupDepartures(plan);
  assert.deepEqual(
    groups.map((group) => [group.playbook.id, group.task]),
    [
      ["books", "write"],
      ["consulting", "review"],
    ],
  );
});

test("seat_filled entries are answered apart and need no reason", () => {
  const plan = {
    use: "adapted",
    items: [{ ...books, name: "Books to Skills" }],
    departures: [
      {
        key: "seat_filled:write/checker",
        playbook: books,
        description: "checker filled by researcher.",
        seat: { kind: "agent", ref: "researcher" },
      },
    ],
  };
  assert.equal(departureCount(plan), 0);
  const [group] = groupDepartures(plan);
  assert.equal(group.changes.length, 0);
  assert.equal(group.filled.length, 1);
});

test("Task statuses arrive apart as well as inside departures", () => {
  const plan = {
    use: "as_written",
    items: [{ ...books, name: "Books to Skills" }],
    tasks: [
      { playbook: books, task: "write", status: "not_started" },
      { playbook: books, task: "themes", status: "left_out" },
    ],
  };
  const groups = groupDepartures(plan);
  assert.deepEqual(
    groups.map((group) => [
      group.task,
      group.statuses.map((departure) => departureStatus(departure)),
    ]),
    [
      ["write", ["not_started"]],
      ["themes", ["left_out"]],
    ],
  );
  assert.equal(departureCount(plan), 0);
});

test("a task_removed key names the Task without its Playbook prefix", () => {
  assert.equal(
    departureTask({
      key: "task_removed:books.write",
      playbook: books,
      description: "",
    }),
    "write",
  );
  assert.equal(
    departureTask({
      key: "left_as_written",
      playbook: books,
      description: "",
    }),
    null,
  );
});
