import { linkOptions } from "@tanstack/react-router";
import type { InboxItem } from "../api/types.ts";
import { historyOf } from "../tasks/model.ts";

/** What has waited longest comes first. */
export function orderInbox(items: InboxItem[]): InboxItem[] {
  return [...items].sort((left, right) =>
    left.created_at.localeCompare(right.created_at),
  );
}
/** One thing can wait for two reasons, so its id alone does not name an item. */
export function keyOf({ kind, id }: InboxItem): string {
  return `${kind}:${id}`;
}
/**
 * What came since the last look. The first one shows what was there before,
 * so nothing of it is news.
 */
export function newItems(
  known: ReadonlySet<string> | null,
  items: InboxItem[],
): InboxItem[] {
  return known ? items.filter((item) => !known.has(keyOf(item))) : [];
}
/** What the person knows it by. */
export function titleOf({ task_title, summary }: InboxItem): string {
  return task_title ?? summary;
}

/** The place that shows exactly what waits. */
export function destinationOf({
  id,
  kind,
  tenant_id: tenant,
  workspace_id: ws,
  task_id: task,
  run_id,
}: InboxItem) {
  // It is no card that an answer settles, but a Run to look at.
  if (kind === "run_alert" && ws && task && run_id)
    return historyOf(ws, { task_id: task, run_id });
  if (ws && task)
    return linkOptions({
      to: "/w/$ws/tasks/$task",
      params: { ws, task },
      search: { card: id },
    });
  if (ws && kind === "duty_attention")
    return linkOptions({
      to: "/w/$ws/duties",
      params: { ws },
      search: { duty: id },
    });
  if (kind === "budget_exhausted")
    return linkOptions({
      to: "/t/$tenant/spending",
      params: { tenant },
      search: ws ? { workspace: ws } : {},
    });
  return linkOptions({
    to: "/t/$tenant/registry",
    params: { tenant },
    search: { kind: "connections", item: id },
  });
}
