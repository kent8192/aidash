import type { BoardEntry, BoardEntryKind } from "../api/types.ts";
import type { StatusTone } from "../ui.tsx";

/** The Board's lanes, from what is planned to what was judged. */
const boardLanes: readonly BoardEntryKind[] = [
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
export type BoardLane = { kind: BoardEntryKind; entries: BoardEntry[] };

/**
 * Sorts the Board into lanes, newest entry first. The Board is a selection of
 * the conversation's Messages and has no state of its own.
 */
export function projectBoard(board: BoardEntry[]): BoardLane[] {
  return boardLanes.map((kind) => ({
    kind,
    entries: board
      .filter(({ message }) => message.board_kind === kind)
      .sort((left, right) =>
        right.message.created_at.localeCompare(left.message.created_at),
      ),
  }));
}
/** A newer version is a hint: the entry still means the one it names. */
export function hasNewerVersion(
  artifact: BoardEntry["artifacts"][number],
): boolean {
  return artifact.newest_version > artifact.version;
}
