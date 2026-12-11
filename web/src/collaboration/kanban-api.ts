import { apiFetch } from "../transport";
import type { Kanban } from "../generated/models";
export type { KanbanCard } from "../generated/models";

export const columns = [
  "planning",
  "your_turn",
  "doing",
  "stuck",
  "ended",
] as const;
export type Column = (typeof columns)[number];

export function readKanban(
  node: string,
  signal: AbortSignal,
  after?: { column: Column; number: number },
) {
  const query = after
    ? "?" + new URLSearchParams({ [after.column]: String(after.number) })
    : "";
  return apiFetch<Kanban>(
    `/api/nodes/${encodeURIComponent(node)}/kanban${query}`,
    { signal },
  );
}
