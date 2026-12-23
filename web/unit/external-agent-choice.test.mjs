import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  externalAgentChoiceKey,
  parseExternalAgentChoice,
} from "../src/collaboration/external-agent-choice-model.ts";

const request = (prompt, kind = "CONFIRMATION") => ({
  kind,
  prompt: typeof prompt === "string" ? prompt : JSON.stringify(prompt),
});
const hold = {
  kind: "external_agent_profile_hold",
  hold: "api_key",
  profile: { tenant: "acme", harness: "claude_code" },
  detail: "The personal secret was rejected",
  choices: ["retry", "decline"],
};
const reconciliation = {
  kind: "external_agent_reconciliation",
  profile: { tenant: "acme", harness: "codex" },
  detail: "disconnected",
  choices: ["retry", "accept_partial", "fail"],
};

test("both external agent decisions offer the server's choices", () => {
  assert.deepEqual(parseExternalAgentChoice(request(hold)), {
    kind: hold.kind,
    harness: "claude_code",
    detail: hold.detail,
    choices: hold.choices,
  });
  assert.deepEqual(
    parseExternalAgentChoice(request(reconciliation))?.choices,
    reconciliation.choices,
  );
});

test("any other request keeps its ordinary answer form", () => {
  for (const other of [
    request("Deploy now?"),
    request("null"),
    request({ kind: "toString", choices: ["retry"] }),
    request({ ...hold, choices: undefined }),
    request({ ...hold, choices: ["delete_everything"] }),
    request(hold, "QUESTION"),
  ])
    assert.equal(parseExternalAgentChoice(other), null, other.prompt);
});

test("every question, choice and effect has a text in both languages", () => {
  for (const locale of ["en-US", "ja-JP"]) {
    const texts = JSON.parse(
      readFileSync(
        new URL(`../src/locales/${locale}.json`, import.meta.url),
        "utf8",
      ),
    );
    for (const { kind, choices } of [hold, reconciliation]) {
      assert.ok(texts[`${kind}_question`], `${locale} ${kind}`);
      for (const choice of choices) {
        const key = externalAgentChoiceKey(kind, choice);
        assert.ok(texts[key], `${locale} ${key}`);
        assert.ok(texts[`${key}_effect`], `${locale} ${key}_effect`);
      }
    }
  }
});
