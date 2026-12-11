import { apiFetch } from "../transport";

// Replace with the generated client when node-kanban is in the web OpenAPI export.
export const columns = [
  "planning",
  "your_turn",
  "doing",
  "stuck",
  "ended",
] as const;
export type Column = (typeof columns)[number];
import type { PlaybookPlanView } from "../topology/playbook-plan";

export type KanbanCard = {
  thread_id: string;
  number: number;
  title: string;
  shape?: string;
  participant_count?: number;
  why?: string;
  requester: string;
  conducted: boolean;
  column: Column;
  ending: "completed" | "cancelled" | "abandoned" | null;
  open_questions: number;
  open_approvals: number;
  tasks_by_status: Record<string, number>;
  last_changed_at: string;
  closed_at: string | null;
  // Set only in the last 7 days before an idle failed Thread closes.
  closes_at?: string;
  // Why a Task waits for room for its Task Pod, naming what holds it (#1384).
  capacity_wait?: string;
  /** The Playbooks this Thread used and its departures (#1497 §4). */
  playbooks?: PlaybookPlanView;
};
type Board = Record<
  Column,
  { cards: KanbanCard[]; next_cursor: number | null }
> & { duty_stacks?: Record<string, KanbanCard[]> };

export function readKanban(
  node: string,
  signal: AbortSignal,
  after?: { column: Column; number: number },
) {
  const query = after
    ? "?" + new URLSearchParams({ [after.column]: String(after.number) })
    : "";
  return apiFetch<Board>(
    `/api/nodes/${encodeURIComponent(node)}/kanban${query}`,
    { signal },
  );
}
