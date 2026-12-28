import { test } from "node:test";
import assert from "node:assert/strict";
import {
  answerDeadlineBounds,
  answeredAtDeadline,
  approvalModes,
  bypassNeedsConfirmation,
  deadlineDraft,
  deadlineSeconds,
  deadlineUpdate,
  decisionScope,
  modeAllowed,
  preferencesUpdate,
  refusedBy,
  ruleInput,
  threadModeOptions,
} from "../src/approval-settings-model.ts";

const choices = (allowed, reasons = {}) =>
  approvalModes.map((mode) => ({
    mode,
    allowed: allowed.includes(mode),
    reason: reasons[mode] ?? (allowed.includes(mode) ? null : "policy"),
  }));

test("a mode is offered only when the Tenant's policy reports it allowed", () => {
  const modes = choices(["manual", "dont_ask"]);
  assert.equal(modeAllowed(modes, "manual"), true);
  assert.equal(modeAllowed(modes, "bypass"), false);
  assert.equal(modeAllowed([], "manual"), false);
});

test("the first choice of Bypass asks for confirmation, later ones do not", () => {
  const first = { bypass_accepted_at: null };
  const accepted = { bypass_accepted_at: "2026-10-19T00:00:00Z" };
  assert.equal(bypassNeedsConfirmation(first, "bypass"), true);
  assert.equal(bypassNeedsConfirmation(accepted, "bypass"), false);
  for (const mode of ["manual", "auto", "dont_ask"])
    assert.equal(bypassNeedsConfirmation(first, mode), false);
});

test("a default mode is saved with the revision and keeps the Answer Deadline", () => {
  const stored = { revision: 4, answer_deadline_seconds: 600 };
  assert.deepEqual(preferencesUpdate(stored, "dont_ask", false), {
    expected_revision: 4,
    default_mode: "dont_ask",
    answer_deadline_seconds: 600,
    accept_bypass: false,
  });
  assert.equal(
    preferencesUpdate(
      { revision: 0, answer_deadline_seconds: null },
      "manual",
      false,
    ).answer_deadline_seconds,
    null,
  );
});

test("a rule names every target of its kind or exactly one", () => {
  assert.deepEqual(
    ruleInput({ kind: "outbound", every: true, target: "", effect: "deny" }),
    {
      ok: true,
      input: { kind: "outbound", effect: "deny", target: "every" },
    },
  );
  assert.deepEqual(
    ruleInput({
      kind: "tool_call",
      every: false,
      target: "  tool:crm#invoke ",
      effect: "allow",
    }),
    {
      ok: true,
      input: {
        kind: "tool_call",
        effect: "allow",
        target: { exact: "tool:crm#invoke" },
      },
    },
  );
});

test("an unknown block reason still reads as a block by Auto", () => {
  assert.deepEqual(refusedBy({ mode: "auto", reason: "vibes" }), {
    by: "auto",
    reason: null,
  });
  assert.deepEqual(refusedBy({ mode: "auto" }), { by: "auto", reason: null });
});

test("a refusal this dashboard has nothing to say about is not read", () => {
  for (const unknown of [
    null,
    undefined,
    "dont_ask",
    {},
    { rule: "" },
    { policy: "tenant" },
    { mode: "bypass" },
  ])
    assert.equal(refusedBy(unknown), null);
});

const view = (mode, allowed = ["manual", "auto", "dont_ask", "bypass"]) => ({
  mode,
  default_mode: "manual",
  modes: choices(allowed),
});

test("a Thread without its own mode shows the default and offers every allowed mode", () => {
  const { selected, options } = threadModeOptions(view(null));
  assert.equal(selected, "default");
  assert.deepEqual(
    options.map((option) => [option.value, option.mode, option.unavailable]),
    [
      ["default", "manual", null],
      ["manual", "manual", null],
      ["auto", "auto", null],
      ["dont_ask", "dont_ask", null],
      ["bypass", "bypass", null],
    ],
  );
});

test("a Thread preserves the reported reason when the approval judge is unavailable", () => {
  for (const reason of ["decider_unapproved", "no_decider"]) {
    const { options } = threadModeOptions({
      ...view(null),
      modes: choices(["manual", "dont_ask", "bypass"], { auto: reason }),
    });
    assert.equal(options.find((o) => o.value === "auto").unavailable, reason);
  }
});

test("only Allow for this Run carries a scope", () => {
  const grant = { targets: ["tool:crm@1#invoke"], minutes: 15, now: 1_000_000 };
  assert.deepEqual(decisionScope("allow_run", grant), {
    targets: ["tool:crm@1#invoke"],
    expires_at: new Date(1_000_000 + 15 * 60000).toISOString(),
  });
  for (const choice of ["allow_once", "allow_always", "deny"])
    assert.deepEqual(decisionScope(choice, grant), {
      targets: null,
      expires_at: null,
    });
});

test("an Answer Deadline round-trips through its draft without drifting", () => {
  for (const seconds of [60, 61, 90, 300, 3600, 5400, 86400, 30 * 86400])
    assert.deepEqual(deadlineSeconds(deadlineDraft(seconds)), {
      ok: true,
      seconds,
    });
});

test("an Answer Deadline outside a minute to 30 days is refused before it is sent", () => {
  const draft = (amount, unit) => ({ none: false, amount, unit });
  for (const amount of ["", "  ", "0", "-5", "soon", "Infinity"])
    assert.deepEqual(deadlineSeconds(draft(amount, "minutes")), {
      ok: false,
      problem: "amount_required",
    });
  assert.equal(deadlineSeconds(draft("0.5", "minutes")).problem, "too_short");
  assert.equal(deadlineSeconds(draft("1", "minutes")).ok, true);
  assert.equal(deadlineSeconds(draft("720", "hours")).ok, true);
  assert.equal(deadlineSeconds(draft("721", "hours")).problem, "too_long");
  assert.equal(deadlineSeconds(draft("30", "days")).ok, true);
  assert.equal(deadlineSeconds(draft("30.01", "days")).problem, "too_long");
  assert.equal(
    answerDeadlineBounds.max,
    deadlineSeconds(draft("30", "days")).seconds,
  );
});

test("saving the Answer Deadline keeps the default mode and never records Bypass", () => {
  const stored = { revision: 7, default_mode: "bypass" };
  assert.deepEqual(deadlineUpdate(stored, 900), {
    expected_revision: 7,
    default_mode: "bypass",
    answer_deadline_seconds: 900,
    accept_bypass: false,
  });
  assert.equal(deadlineUpdate(stored, null).answer_deadline_seconds, null);
});

test("only the system's answer at the Answer Deadline reads as no answer", () => {
  const missed = { answered: false, reason: "answer_deadline" };
  assert.equal(
    answeredAtDeadline({ response: missed, answered_by: "system" }),
    true,
  );
  assert.equal(
    answeredAtDeadline({ response: missed, answered_by: "alice" }),
    false,
  );
  assert.equal(
    answeredAtDeadline({
      response: { approved: false, expired: true },
      answered_by: "system",
    }),
    false,
  );
  assert.equal(
    answeredAtDeadline({ response: "tokyo", answered_by: "system" }),
    false,
  );
  for (const other of [null, undefined, "system", { response: null }])
    assert.equal(answeredAtDeadline(other), false);
});
