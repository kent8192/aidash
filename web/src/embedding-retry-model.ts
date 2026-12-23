export type EmbeddingRef = { id: string; version: string };
export type EmbeddingRetry = {
  attempt: string;
  target: string;
  source: "drive" | "thread";
  ordinal: number;
  cost_micros: number | null;
};
export type RetryDecision = "approve" | "decline";

export function versionKey(reference: EmbeddingRef) {
  return `${reference.id}@${reference.version}`;
}

// Build the mutation from the displayed prompt. Estimates have no attempt,
// and a later model selection cannot be substituted into an old decision.
export function switchAnswer(
  view: {
    settings: { pending: EmbeddingRef | null; revision: number };
    retry?: EmbeddingRetry | null;
  },
  decision: RetryDecision,
) {
  const { pending, revision } = view.settings;
  const retry = view.retry;
  if (
    !pending ||
    !retry?.attempt ||
    retry.target !== versionKey(pending) ||
    !Number.isSafeInteger(revision)
  )
    return null;
  return {
    embedding: pending,
    expected_revision: revision,
    retry: { attempt: retry.attempt, decision },
  };
}

export function driveAnswer(
  request: { id: string; retry: EmbeddingRetry },
  decision: RetryDecision,
) {
  if (
    !request.id ||
    !request.retry?.attempt ||
    request.retry.source !== "drive"
  )
    return null;
  return {
    action: "decide_index_retry",
    id: request.id,
    retry: { attempt: request.retry.attempt, decision },
  };
}
