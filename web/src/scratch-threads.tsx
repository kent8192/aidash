import { useInfiniteQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { apiFetch, dashboardContext, transportGeneration } from "./transport";
import type { KanbanCard } from "./collaboration/kanban-api";
import { Button } from "./components/ui/button";
import { Hint, Notice } from "./components/patterns";
import { useI18n } from "./ui";

// Replace with the generated client when scratch-threads is in the web OpenAPI export.
export type ScratchThreadCard = KanbanCard & {
  duty: { id: string; title: string } | null;
};
export type ScratchThreads = {
  node_default: boolean;
  cards: ScratchThreadCard[];
  next_cursor: number | null;
  /** Running Tasks in Threads the caller may read. */
  running_tasks: string[];
};

export function readScratchThreads(
  space: string,
  signal?: AbortSignal,
  before?: number,
) {
  const query =
    before == null ? "" : "?" + new URLSearchParams({ before: String(before) });
  return apiFetch<ScratchThreads>(
    `/api/scratch-spaces/${encodeURIComponent(space)}/threads${query}`,
    { signal },
  );
}

/** The Cards that work in a named space, newest first, as far as the person
 *  may read them (#724). A Thread they may not read is never hinted at. */
export function useScratchThreads(space: string, enabled: boolean) {
  return useInfiniteQuery({
    enabled,
    queryKey: [
      "scratch-threads",
      dashboardContext(),
      transportGeneration(),
      space,
    ],
    queryFn: ({ pageParam, signal }) =>
      readScratchThreads(space, signal, pageParam),
    initialPageParam: undefined as number | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
    retry: false,
  });
}

const SHOWN_IN_CONFIRM = 5;

/** The lines a clear or delete confirmation adds for a named space: running
 *  Tasks first, then up to five Card titles, then a sentence that is always
 *  the same, so it reveals nothing about Threads the person cannot see. */
export function affectedLines(
  t: (key: string) => string,
  cards: ScratchThreadCard[],
  more: boolean,
  running: string[],
): string {
  const lines: string[] = [];
  if (running.length) lines.push(t("scratchRunningTasks"), ...running, "");
  if (cards.length) {
    lines.push(t("scratchThreadsUsing"));
    for (const card of cards.slice(0, SHOWN_IN_CONFIRM))
      lines.push(`T-${card.number} ${card.title}`);
    // A next page exists only after a full page, so `more` implies `rest > 0`.
    const rest = cards.length - SHOWN_IN_CONFIRM;
    if (rest > 0)
      lines.push(
        t("scratchThreadsMore").replace("{n}", `${rest}${more ? "+" : ""}`),
      );
    lines.push("");
  }
  lines.push(t("scratchThreadsHidden"));
  return "\n\n" + lines.join("\n");
}

export function SpaceThreads({
  threads,
}: {
  threads: ReturnType<typeof useScratchThreads>;
}) {
  const { t } = useI18n();
  const cards = threads.data?.pages.flatMap((page) => page.cards) ?? [];
  return (
    <section aria-labelledby="scratch-threads" className="grid gap-2">
      <strong id="scratch-threads">{t("scratchThreadsUsing")}</strong>
      {threads.isError && !threads.isFetchNextPageError ? (
        <Notice role="alert">{t("scratchThreadsLoadError")}</Notice>
      ) : threads.isLoading ? (
        <Hint>{t("scratchLoading")}</Hint>
      ) : cards.length === 0 ? (
        <Hint>{t("scratchThreadsNone")}</Hint>
      ) : (
        <ul className="grid gap-1">
          {cards.map((card) => (
            <li key={card.thread_id}>
              <Link
                to="/$section"
                params={{ section: "collaboration" }}
                search={{ channel: card.thread_id }}
                className="underline"
              >
                T-{card.number} {card.title}
              </Link>{" "}
              · {t("kanban_" + card.column)}
              {card.duty && (
                <>
                  {" "}
                  · {t("duty")} · {card.duty.title}
                </>
              )}
            </li>
          ))}
        </ul>
      )}
      {threads.hasNextPage && (
        <Button
          disabled={threads.isFetchingNextPage}
          onClick={() => void threads.fetchNextPage()}
        >
          {t("kanbanMore")}
        </Button>
      )}
      {threads.isFetchNextPageError && (
        <Notice role="alert">{t("scratchThreadsLoadError")}</Notice>
      )}
      <Hint>{t("scratchThreadsHidden")}</Hint>
    </section>
  );
}

/** The Node's own space is used by every Thread of the Node, so its list is
 *  the Node's Kanban. */
export function DefaultSpaceThreads() {
  const { t } = useI18n();
  return (
    <Hint>
      {t("scratchDefaultThreads")}{" "}
      <Link to="/$section" params={{ section: "kanban" }} className="underline">
        {t("kanban")}
      </Link>
    </Hint>
  );
}
