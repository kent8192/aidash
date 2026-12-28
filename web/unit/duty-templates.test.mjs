import { test } from "node:test";
import assert from "node:assert/strict";
import {
  agentChoices,
  defaultAgent,
  publishBody,
  publishForm,
  publishProblems,
} from "../src/duty-templates-model.ts";

function draft() {
  return {
    title: "GitHub CI duty",
    mission: "Fix failing CI runs.",
    procedure: "1. Read the failed job.",
    router: { language: "python", source: "print('{}')" },
    watcher: null,
    triggers: [
      {
        kind: "cron",
        expression: "0 9 * * 1-5",
        time_zone: "Asia/Tokyo",
        instruction: "",
      },
      { kind: "webhook", instruction: "" },
    ],
    agent: { id: "ci-fixer", version: "1.0.0" },
  };
}

test("the publish form starts from the Duty and needs an instruction for every trigger", () => {
  const form = publishForm(draft());
  assert.equal(form.packageId, "github-ci-duty");
  assert.equal(form.version, "1.0.0");
  assert.deepEqual(publishProblems(form, draft()).sort(), [
    "author",
    "instruction",
  ]);
  const filled = {
    ...form,
    author: " Acme ",
    instructions: {
      time: " Weekday mornings. ",
      webhook: "Add the URL as a workflow_run webhook.",
    },
  };
  assert.deepEqual(publishProblems(filled, draft()), []);
  assert.deepEqual(publishBody(filled, draft(), "key-1"), {
    package_id: "github-ci-duty",
    version: "1.0.0",
    author: "Acme",
    description: "",
    triggers: [
      { kind: "time", instruction: "Weekday mornings." },
      {
        kind: "webhook",
        instruction: "Add the URL as a workflow_run webhook.",
      },
    ],
    suggest_agent: true,
    idempotency_key: "key-1",
  });
  assert.deepEqual(
    publishProblems({ ...filled, version: "1.0", packageId: "a b" }, draft()),
    ["package_id", "version"],
  );
});

test("the suggested Agent is preselected only when the Node approved it", () => {
  const agents = [
    { id: "ci-fixer", version: "1.0.0" },
    { id: "reporter", version: "2.0.0" },
  ];
  const approvals = [
    { entry_id: "reporter", entry_version: "2.0.0", enabled: true },
    { entry_id: "ci-fixer", entry_version: "1.0.0", enabled: false },
  ];
  const choices = agentChoices(agents, approvals);
  assert.deepEqual(choices, [{ id: "reporter", version: "2.0.0" }]);
  assert.equal(defaultAgent(draft(), choices), undefined);
  assert.deepEqual(defaultAgent(draft(), agents), agents[0]);
  // Without readable approvals every readable Agent stays a choice.
  assert.deepEqual(agentChoices(agents), agents);
});
