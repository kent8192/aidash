import assert from "node:assert/strict";
import test from "node:test";
import { parseExternalAgentChoice } from "../src/collaboration/external-agent-choice-model.ts";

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
