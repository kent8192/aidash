import type { BoardEntry, BoardEntryKind, Message } from "../api/types.ts";
import type { StatusTone } from "../ui.tsx";

/** The kinds of entries, from what is planned to what was judged. */
const boardKinds: readonly BoardEntryKind[] = [
  "announcement",
  "claim",
  "progress",
  "finding",
  "handover",
  "question",
  "candidate_submitted",
  "judge_defect",
  "goal_revised",
];
export const boardTone: Record<BoardEntryKind, StatusTone> = {
  announcement: "neutral",
  claim: "brand",
  progress: "neutral",
  finding: "success",
  handover: "neutral",
  question: "warning",
  candidate_submitted: "brand",
  judge_defect: "danger",
  goal_revised: "brand",
};
/** The part of a conversation that a person looks at: all, or the Board. */
export type Shown = "all" | "board" | BoardEntryKind;
/**
 * The Board is a selection of the conversation's Messages and has no state of
 * its own, so looking at it only leaves some of them out.
 */
export const shownMessages = (messages: Message[], shown: Shown): Message[] => {
  if (shown === "all") return messages;
  return messages.filter(({ board_kind }) =>
    shown === "board" ? board_kind !== null : board_kind === shown,
  );
};
/** The kinds that this Board has, with how many entries there are of each. */
export const countKinds = (
  messages: Message[],
): { kind: BoardEntryKind; count: number }[] => {
  return boardKinds
    .map((kind) => ({ kind, count: shownMessages(messages, kind).length }))
    .filter(({ count }) => count > 0);
};
/** A newer version is a hint: the entry still means the one it names. */
export const hasNewerVersion = (
  artifact: BoardEntry["artifacts"][number],
): boolean => {
  return artifact.newest_version > artifact.version;
};
