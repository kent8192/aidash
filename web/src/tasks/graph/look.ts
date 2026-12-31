import type { CandidateStatus } from "../../api/types.ts";
import type { StatusTone } from "../../ui.tsx";
import { candidateTone } from "../candidates-model.ts";
import type { Figure } from "./cast.ts";
import {
  candidateAt,
  claimAt,
  goalAt,
  isBusyAt,
  isPending,
  runAt,
  taskAt,
  type ClaimMoment,
  type RunMoment,
  type TaskMoment,
} from "./moment.ts";
import type { Story, StoryNode } from "./story.ts";
import { usedAt, type Used } from "./turns.ts";

/** What there is to see of a figure at some moment after it entered. */
export type Look =
  | { kind: "task"; moment: TaskMoment; goal: number }
  | { kind: "person" }
  | { kind: "run"; moment: RunMoment; used: Used }
  | { kind: "claim"; moment: ClaimMoment }
  | { kind: "artifact"; version: number; delivered: boolean }
  | { kind: "candidate"; status: CandidateStatus }
  | { kind: "question"; pending: boolean; answered: boolean }
  | { kind: "consent"; pending: boolean; allowed: boolean }
  /** Of a cluster: how many entered by then, and how many are busy. */
  | { kind: "crowd"; entered: number; busy: number };

export const lookOf = (figure: Figure, at: number, story: Story): Look => {
  const [node, ...others] = figure.members;
  if (others.length === 0) return nodeLook(node, at, story);
  const entered = figure.members.filter(({ born }) => born <= at);
  return {
    kind: "crowd",
    entered: entered.length,
    busy: entered.filter((member) => isBusy(member, at)).length,
  };
};

const nodeLook = (node: StoryNode, at: number, story: Story): Look => {
  switch (node.kind) {
    case "task":
      return {
        kind: "task",
        moment: taskAt(story, at),
        goal: goalAt(story, at)?.revision ?? 1,
      };
    case "person":
      return { kind: "person" };
    case "run":
      return {
        kind: "run",
        moment: runAt(node, at),
        used: usedAt(node.tally, at),
      };
    case "claim":
      return { kind: "claim", moment: claimAt(node, at) };
    case "artifact": {
      const shown = node.versions.filter(
        ({ created_at }) => Date.parse(created_at) <= at,
      );
      const { version } = shown.at(-1) ?? node.versions[0];
      return {
        kind: "artifact",
        version,
        delivered:
          story.closed !== null &&
          at >= story.closed &&
          isDelivered(story, node.id),
      };
    }
    case "candidate":
      return { kind: "candidate", status: candidateAt(node, at) };
    case "question":
      return {
        kind: "question",
        pending: isPending(node, at),
        answered: node.answer !== null,
      };
    case "consent":
      return {
        kind: "consent",
        pending: isPending(node, at),
        allowed: node.allowed,
      };
  }
};

const isDelivered = ({ task, node }: Story, artifact: string): boolean => {
  const result =
    task.deliverable_candidate_id && node.get(task.deliverable_candidate_id);
  return (
    !!result &&
    result.kind === "candidate" &&
    result.candidate.artifact_versions.some(
      ({ artifact_id }) => artifact_id === artifact,
    )
  );
};

/** Whether a member of a cluster stands out from the others right now. */
export const isBusy = (node: StoryNode, at: number): boolean => {
  switch (node.kind) {
    case "run":
      return isBusyAt(node, at);
    case "claim":
      return claimAt(node, at).state === "held";
    case "candidate":
      return candidateAt(node, at) === "pending_judgment";
    case "question":
    case "consent":
      return isPending(node, at);
    case "task":
    case "person":
    case "artifact":
      return false;
  }
};

/** The one word by which the stylesheet knows how a figure looks. */
export const stateOf = (look: Look): string => {
  switch (look.kind) {
    case "task":
      return look.moment;
    case "run":
      return look.moment.state === "ended" && look.moment.phase === "failed"
        ? "failed"
        : look.moment.state;
    case "claim":
      return look.moment.state;
    case "artifact":
      return look.delivered ? "accepted" : "published";
    case "candidate":
      return look.status;
    case "question":
    case "consent":
      return look.pending ? "pending" : "settled";
    case "crowd":
      return look.busy > 0 ? "busy" : "calm";
    case "person":
      return "present";
  }
};

export type Badge =
  | "check"
  | "cross"
  | "pause"
  | "alert"
  | "question"
  | "tool"
  | "exit";
/** The sign on the rim, so that no state is told by its colour alone. */
export const badgeOf = (look: Look): Badge | null => {
  switch (look.kind) {
    case "run":
      if (look.moment.state === "acting") return "tool";
      if (look.moment.state === "waiting") return "pause";
      if (look.moment.state === "stalled") return "alert";
      if (look.moment.state !== "ended") return null;
      if (look.moment.phase === "failed") return "cross";
      return look.moment.phase === "completed" ? "check" : "exit";
    case "candidate":
      if (look.status === "accepted") return "check";
      if (look.status === "defect_reported") return "cross";
      return look.status === "needs_human_decision" ? "question" : null;
    case "consent":
      if (look.pending) return "alert";
      return look.allowed ? "check" : "cross";
    case "question":
      return look.pending ? "alert" : look.answered ? "check" : null;
    case "artifact":
      return look.delivered ? "check" : null;
    case "task":
      return look.moment === "completed" ? "check" : null;
    case "person":
    case "claim":
    case "crowd":
      return null;
  }
};

/** The colour in which its state is written where there are words for it. */
export const toneOf = (look: Look): StatusTone => {
  switch (look.kind) {
    case "task":
      switch (look.moment) {
        case "working":
        case "judging":
          return "brand";
        case "waiting":
          return "warning";
        case "completed":
          return "success";
        case "failed":
          return "danger";
        case "quiet":
        case "stopped":
          return "neutral";
      }
      break;
    case "run":
      switch (look.moment.state) {
        case "thinking":
        case "acting":
        case "between": // It still takes part; its next turn has not begun.
          return "brand";
        case "waiting":
        case "stalled":
          return "warning";
        case "ended":
          return look.moment.phase === "failed" ? "danger" : "neutral";
      }
      break;
    case "claim":
      return look.moment.state === "held" ? "brand" : "neutral";
    case "artifact":
      return look.delivered ? "success" : "neutral";
    case "candidate":
      return candidateTone[look.status];
    case "question":
      return look.pending ? "warning" : look.answered ? "success" : "neutral";
    case "consent":
      if (look.pending) return "warning";
      return look.allowed ? "success" : "danger";
    case "crowd":
      return look.busy > 0 ? "brand" : "neutral";
    case "person":
      return "neutral";
  }
  return "neutral";
};
