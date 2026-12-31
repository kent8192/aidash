import type { PeerWaitCondition, PeerWaitRegistration } from "../api/types.ts";
import { isJsonObject } from "../json.ts";

const isCondition = (value: unknown): value is PeerWaitCondition => {
  if (!isJsonObject(value)) return false;
  switch (value.kind) {
    case "mention":
      return true;
    case "reply":
      return typeof value.message_id === "string";
    case "artifact":
      return (
        typeof value.artifact_id === "string" &&
        typeof value.minimum_version === "number"
      );
    case "claim_released":
      return (
        typeof value.claim_id === "string" &&
        (value.claim_generation == null ||
          typeof value.claim_generation === "number")
      );
    case "message_from":
      return typeof value.run_id === "string";
    case "elapsed":
      return typeof value.seconds === "number";
    default:
      return false;
  }
};

/** Only consume the structured registration, never an excerpt of a tool call. */
export const isPeerWait = (value: unknown): value is PeerWaitRegistration =>
  isJsonObject(value) &&
  typeof value.registered_at === "string" &&
  Number.isFinite(Date.parse(value.registered_at)) &&
  typeof value.deadline_at === "string" &&
  Number.isFinite(Date.parse(value.deadline_at)) &&
  typeof value.registered_at_task_seq === "number" &&
  Array.isArray(value.any_of) &&
  value.any_of.every(isCondition) &&
  Array.isArray(value.impossible) &&
  value.impossible.every(
    (item) =>
      isJsonObject(item) &&
      isCondition(item.condition) &&
      typeof item.reason === "string" &&
      [
        "missing_message",
        "run_unavailable",
        "artifact_withdrawn",
        "claim_unavailable",
        "no_other_participant",
      ].includes(item.reason),
  );
