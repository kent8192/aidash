import type {
  CandidateStatus,
  CompletionCandidate,
  Judgment,
} from "../api/types.ts";
import type { StatusTone } from "../ui.tsx";

export const candidateTone: Record<CandidateStatus, StatusTone> = {
  pending_judgment: "brand",
  queued: "neutral",
  superseded: "neutral",
  accepted: "success",
  defect_reported: "danger",
  needs_human_decision: "warning",
};

/** A new Goal revision invalidates what was submitted against an older one. */
export const isOutdated = (
  candidate: CompletionCandidate,
  goalRevision: number,
): boolean => {
  return candidate.goal_revision !== goalRevision;
};
type CandidateLanes = {
  /** At most one candidate per Task is judged at a time. */
  active: CompletionCandidate | null;
  /** Peers' submissions in the order they are judged. */
  queue: CompletionCandidate[];
  settled: CompletionCandidate[];
};
export const candidateLanes = (
  candidates: CompletionCandidate[],
  goalRevision: number,
): CandidateLanes => {
  const oldestFirst = [...candidates].sort((left, right) =>
    left.created_at.localeCompare(right.created_at),
  );
  const eligible = oldestFirst.filter(
    (candidate) => !isOutdated(candidate, goalRevision),
  );
  const active =
    eligible.find((candidate) => candidate.status === "pending_judgment") ??
    null;
  const queue = eligible.filter((candidate) => candidate.status === "queued");
  return {
    active,
    queue,
    settled: oldestFirst
      .filter((candidate) => candidate !== active && !queue.includes(candidate))
      .reverse(),
  };
};

/** The submission that took a superseded candidate's place. */
export const replacementOf = (
  candidate: CompletionCandidate,
  candidates: CompletionCandidate[],
): CompletionCandidate | null => {
  if (candidate.status !== "superseded") return null;
  return (
    candidates
      .filter(
        (other) =>
          other.submitter_run_id === candidate.submitter_run_id &&
          other.goal_revision === candidate.goal_revision &&
          other.created_at > candidate.created_at,
      )
      .sort((left, right) =>
        left.created_at.localeCompare(right.created_at),
      )[0] ?? null
  );
};

export const judgmentTone: Record<Judgment["state"], StatusTone> = {
  investigating: "brand",
  verdict_recorded: "brand",
  adopted: "neutral",
  discarded: "neutral",
  inconclusive: "warning",
};
/** The judgments of one submission, newest first. */
export const judgmentsOf = (
  candidate: CompletionCandidate,
  judgments: Judgment[],
): Judgment[] => {
  return judgments
    .filter((judgment) => judgment.candidate_id === candidate.id)
    .sort((left, right) => right.number - left.number);
};
/** What the judge needs a person to settle about one submission. */
export type JudgeQuestion = {
  candidate_id: string;
  judgment_id: string;
  asked_at: string;
  question: string;
  reason: string;
};
export const openQuestion = (
  candidates: CompletionCandidate[],
  judgments: Judgment[],
): JudgeQuestion | null => {
  for (const candidate of candidates) {
    if (candidate.status !== "needs_human_decision") continue;
    for (const judgment of judgmentsOf(candidate, judgments)) {
      const { state, verdict } = judgment;
      if (state === "adopted" && verdict?.verdict === "needs_human_decision")
        return {
          candidate_id: candidate.id,
          judgment_id: judgment.id,
          asked_at: judgment.settled_at ?? judgment.started_at,
          question: verdict.question,
          reason: verdict.reason,
        };
    }
  }
  return null;
};
