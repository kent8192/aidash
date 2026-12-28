import { test } from "node:test";
import assert from "node:assert/strict";
import {
  DESCRIPTION_MAX,
  GOAL_EXAMPLE_MAX,
  INPUTS_MAX,
  INSTRUCTION_MAX,
  TASKS_MAX,
  TEXT_MAX,
  chars,
  editablePlaybook,
  emptyPlaybook,
  openDuties,
  openSeats,
  playbookTopology,
  playbookViolations,
  agentMissingRows,
  recommendedAgents,
  readPlaybookUpload,
  reviewDocument,
  violationText,
  violationsFromError,
} from "../src/topology/playbook.ts";

const team = () => ({
  participants: [
    { id: "writer", kind: "agent", ref: "book-skill-writer", why: "Writes" },
    {
      id: "checker",
      kind: "any",
      description: "Checks a Skill.",
      why: "Independent check",
    },
  ],
  threads: [
    {
      id: "handover",
      participants: ["writer", "checker"],
      writers: ["writer", "checker"],
      ask: [],
      pass: [["writer", "checker"]],
      why: "Hand a Skill to the check",
    },
  ],
  entry_points: ["writer"],
  exit_points: ["checker"],
  why_entry_exit: "Work leaves after the check",
  load_balancing: [],
});
const base = () => ({
  description: "Use for turning scanned book PDFs into Skills.",
  inputs: [{ name: "books", description: "The PDF files, one per book." }],
  goal_example: "Every book has a Skill.",
  tasks: [
    {
      id: "write",
      deliverable: "One Skill per book.",
      completion_criteria: "Every book has a Skill.",
      dependencies: [],
      topology: team(),
    },
  ],
});
test("the contract's example decodes and passes every check", () => {
  const playbook = editablePlaybook(JSON.parse(JSON.stringify(base())));
  assert.ok(playbook);
  assert.deepEqual(playbookViolations(playbook), []);
  assert.deepEqual(openSeats(playbook), [["write", "checker"]]);
});

test("editing a Node seat keeps its Agent selection in the team", () => {
  const value = base();
  const seat = {
    id: "checker",
    kind: "node",
    ref: "aidash://peer/brave-otter-k3m9q2xa",
    agent: "reviewer@1.2.3",
    why: "Checks the result.",
  };
  value.tasks[0].topology.participants[1] = seat;
  const playbook = editablePlaybook(value);
  assert.deepEqual(playbook.tasks[0].topology.participants[1], seat);
  assert.deepEqual(playbookViolations(playbook), []);
  assert.deepEqual(playbookTopology(playbook.tasks[0]).participants[1], {
    id: seat.id,
    node: seat.ref,
    agent: seat.agent,
    why: seat.why,
  });
  delete seat.ref;
  seat.description = "Ask the partner Node.";
  assert.ok(
    playbookViolations(value).some(
      (v) => v.path === "/tasks/write/topology/participants/checker/agent",
    ),
  );
});

test("lengths count characters at each limit and one past it", () => {
  const at = base();
  at.description = "a".repeat(DESCRIPTION_MAX);
  assert.equal(
    playbookViolations(at).some((v) => v.path === "/description"),
    false,
  );
  at.description = "a".repeat(DESCRIPTION_MAX + 1);
  assert.ok(playbookViolations(at).some((v) => v.path === "/description"));

  const goal = base();
  goal.goal_example = "b".repeat(GOAL_EXAMPLE_MAX + 1);
  assert.ok(playbookViolations(goal).some((v) => v.path === "/goal_example"));

  const instruction = base();
  instruction.tasks[0].topology.participants[0].instruction = "c".repeat(
    INSTRUCTION_MAX + 1,
  );
  assert.ok(
    playbookViolations(instruction).some((v) =>
      v.path.endsWith("/instruction"),
    ),
  );
  instruction.tasks[0].topology.participants[0].instruction = "c".repeat(
    INSTRUCTION_MAX,
  );
  assert.equal(
    playbookViolations(instruction).some((v) =>
      v.path.endsWith("/instruction"),
    ),
    false,
  );

  const why = base();
  why.tasks[0].topology.participants[0].why = "d".repeat(TEXT_MAX + 1);
  assert.ok(playbookViolations(why).some((v) => v.path.endsWith("/why")));

  const description = base();
  description.tasks[0].topology.participants[1].description = "e".repeat(
    TEXT_MAX + 1,
  );
  assert.ok(
    playbookViolations(description).some((v) =>
      v.path.endsWith("/description"),
    ),
  );
});

test("the whole document is at most 1 MiB of JSON", () => {
  const playbook = base();
  playbook.goal_example = "x".repeat(1024 * 1024 + 1);
  assert.ok(
    playbookViolations(playbook).some((v) => v.rule === "document_size"),
  );
});

test("each seat rule is checked at its path", () => {
  const anyRef = base();
  anyRef.tasks[0].topology.participants[1].ref = "checker@1.0.0";
  assert.ok(
    playbookViolations(anyRef).some((v) =>
      v.message.includes("any seat is an Open Seat"),
    ),
  );

  const harness = base();
  harness.tasks[0].topology.participants[0].harness = "codex";
  assert.ok(
    playbookViolations(harness).some((v) => v.path.endsWith("/harness")),
  );

  const noDescription = base();
  delete noDescription.tasks[0].topology.participants[1].description;
  assert.ok(
    playbookViolations(noDescription).some((v) =>
      v.message.includes("Describe the seat"),
    ),
  );

  const model = base();
  model.tasks[0].topology.participants[1].model = "best";
  assert.ok(playbookViolations(model).some((v) => v.path.endsWith("/model")));

  const person = base();
  person.tasks[0].topology.participants[1] = {
    id: "checker",
    kind: "person",
    ref: "alice",
    why: "A person signs off",
  };
  assert.ok(
    playbookViolations(person).some((v) => v.path.endsWith("/checker/ref")) ===
      false,
  );
});

test("Task ids, parents, producers and cycles are checked", () => {
  const duplicate = base();
  duplicate.tasks.push({ ...duplicate.tasks[0] });
  assert.ok(
    playbookViolations(duplicate).some((v) => v.message.includes("unique")),
  );

  const parent = base();
  parent.tasks[0].parent = "missing";
  assert.ok(playbookViolations(parent).some((v) => v.path.endsWith("/parent")));

  const producer = base();
  producer.tasks[0].dependencies = [
    { producer: "missing", result: "A book", confirmed_by: "conductor" },
  ];
  assert.ok(
    playbookViolations(producer).some((v) => v.path.endsWith("/producer")),
  );

  const dependencyCycle = base();
  dependencyCycle.tasks = [
    {
      ...base().tasks[0],
      id: "one",
      dependencies: [
        { producer: "two", result: "R", confirmed_by: "conductor" },
      ],
    },
    {
      ...base().tasks[0],
      id: "two",
      dependencies: [
        { producer: "one", result: "R", confirmed_by: "conductor" },
      ],
    },
  ];
  assert.ok(
    playbookViolations(dependencyCycle).some((v) => v.rule === "cycle"),
  );

  const parentCycle = base();
  parentCycle.tasks = [
    { ...base().tasks[0], id: "one", parent: "two", dependencies: [] },
    { ...base().tasks[0], id: "two", parent: "one", dependencies: [] },
  ];
  assert.ok(playbookViolations(parentCycle).some((v) => v.rule === "cycle"));
});

function exported(config) {
  return JSON.stringify(
    {
      id: "books",
      version: "1",
      name: { en: "Books" },
      description: { en: "Read" },
      config,
    },
    null,
    2,
  );
}

test("a pretty export round trips at the compact config byte limit", () => {
  const config = base();
  config.tasks = Array.from({ length: 32 }, (_, i) => ({
    ...base().tasks[0],
    id: "t" + i,
    deliverable: "a".repeat(31500),
  }));
  const size = () => Buffer.byteLength(JSON.stringify(config));
  config.tasks[0].deliverable += "b".repeat(1024 * 1024 - size());
  assert.ok(Buffer.byteLength(exported(config)) > 1024 * 1024);
  const result = readPlaybookUpload(exported(config));
  assert.equal(result.ok, true, result.message);
  assert.deepEqual(result.violations, []);
  assert.deepEqual(result.file.config, config);
  config.tasks[0].deliverable += "z";
  assert.equal(readPlaybookUpload(exported(config)).ok, false);
});

test("review and import reject fields that an editable draft would drop", () => {
  for (const [edit, path] of [
    [(config) => config.inputs.push(null), "/inputs/1"],
    [
      (config) => {
        config.tasks[0].topology.shape = { one: "writer" };
      },
      "/tasks/write/topology/shape",
    ],
    [
      (config) => {
        config.goal_example = 7;
      },
      "/goal_example",
    ],
    [
      (config) => {
        config.tasks[0].parent = 1;
      },
      "/tasks/write/parent",
    ],
    [
      (config) => {
        config.tasks[0].required_byproducts = ["a.txt", 42];
      },
      "/tasks/write/required_byproducts/1",
    ],
    [
      (config) => {
        config.tasks[0].topology.load_balancing = [null];
      },
      "/tasks/write/topology/load_balancing/0",
    ],
    [
      (config) => {
        config.tasks[0].topology.entry_points.push(null);
      },
      "/tasks/write/topology/entry_points/1",
    ],
  ]) {
    const config = base();
    edit(config);
    assert.equal(reviewDocument(config), null, path);
    const result = readPlaybookUpload(exported(config));
    assert.equal(result.ok, false, path);
    assert.ok(result.message.includes(path), result.message);
  }
});

test("a Playbook keeps its Duties and names the standing ones to choose", () => {
  const duties = [
    {
      kind: "seat",
      id: "nightly",
      why: "It runs every night",
      duty: { title: "Nightly", mission: "Check the ledger." },
    },
    { kind: "standing", id: "inbox", why: "It reads the mail" },
    {
      kind: "standing",
      id: "archive",
      why: "It watches the archive",
      duty: "0198c1a4-0000-7000-8000-000000000001",
      wait: { condition: "The archive is published", matches: {} },
    },
  ];
  const source = {
    description: "Checks a Skill.",
    tasks: [
      {
        id: "check",
        deliverable: "A checked Skill",
        completion_criteria: "It works.",
        topology: { ...team(), duties },
      },
    ],
  };
  const playbook = editablePlaybook(source);
  assert.ok(playbook);
  assert.deepEqual(playbook.tasks[0].topology.duties, duties);
  assert.deepEqual(playbookTopology(playbook.tasks[0]).duties, duties);
  assert.deepEqual(
    openDuties(playbook).map(({ key }) => key),
    ["check/inbox"],
  );
  // The same keys the server writes, so that no two Duties share one.
  const keys = [
    ["a/b", "c"],
    ["a", "b/c"],
    ["a~1b", "c"],
  ].map(([task, duty]) => {
    const [first] = playbook.tasks;
    const [open] = duties.filter((duty) => duty.kind === "standing");
    const renamed = { ...open, id: duty };
    delete renamed.duty;
    return openDuties({
      ...playbook,
      tasks: [
        {
          ...first,
          id: task,
          topology: { ...first.topology, duties: [renamed] },
        },
      ],
    }).map(({ key }) => key);
  });
  assert.deepEqual(keys, [["a~1b/c"], ["a/b~1c"], ["a~01b/c"]]);
});

