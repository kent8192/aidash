/** The lines a clear or delete confirmation adds for a named Scratch Space.
 *  Running Tasks come first, then the five newest readable Card titles, then
 *  the true number of the rest from the API (`ScratchThreads.total`), then a
 *  sentence that is always the same so it reveals nothing about Threads the
 *  person cannot see (#724). A delete adds the Duties it stops the same way
 *  (#1377). Both lists come from a first page read when the confirmation
 *  opens; `null` means that read failed, and the confirmation says so. */

export const SHOWN_IN_CONFIRM = 5;

export type ConfirmCard = { number: number; title: string };
export type ConfirmThreads = { cards: ConfirmCard[]; total: number } | null;
export type ConfirmDuties = {
  duties: { title: string }[];
  total: number;
} | null;

function listed<T>(
  lines: string[],
  t: (key: string) => string,
  heading: string,
  items: T[],
  total: number,
  line: (item: T) => string,
) {
  if (!items.length) return;
  lines.push(t(heading));
  for (const item of items.slice(0, SHOWN_IN_CONFIRM)) lines.push(line(item));
  // The server counts every readable item; one page may hold fewer.
  const rest = Math.max(total - SHOWN_IN_CONFIRM, 0);
  if (rest > 0) lines.push(t("scratchThreadsMore").replace("{n}", `${rest}`));
  lines.push("");
}

export function affectedLines(
  t: (key: string) => string,
  threads: ConfirmThreads,
  running: string[],
  duties?: ConfirmDuties,
): string {
  const lines: string[] = [];
  if (running.length) lines.push(t("scratchRunningTasks"), ...running, "");
  if (threads === null) lines.push(t("scratchThreadsLoadError"), "");
  else
    listed(
      lines,
      t,
      "scratchThreadsUsing",
      threads.cards,
      threads.total,
      (card) => `T-${card.number} ${card.title}`,
    );
  lines.push(t("scratchThreadsHidden"));
  // Only a delete passes Duties: clearing a space stops none.
  if (duties !== undefined) {
    lines.push("");
    if (duties === null) lines.push(t("scratchDutiesLoadError"), "");
    else
      listed(
        lines,
        t,
        "scratchDutiesStopping",
        duties.duties,
        duties.total,
        (duty) => duty.title,
      );
    lines.push(t("scratchDutiesHidden"));
  }
  return "\n\n" + lines.join("\n");
}
