import { OutcomeBadges } from "./card-outcome";
import { useEffect } from "react";
import {
  useQuery,
  useInfiniteQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { Button } from "../components/ui/button";
import { Alert } from "../components/patterns";
import { useI18n } from "../ui";
import { transportGeneration } from "../transport";
import {
  columns,
  readKanban,
  type Column,
  type KanbanCard,
} from "./kanban-api";
import {
  playbookCardLine,
  PlaybookPlanPanel,
} from "../topology/playbook-plan-panel";

type Props = { node: string; open: (card: KanbanCard) => void };

export function Kanban({ node, open }: Props) {
  const { t } = useI18n();
  const client = useQueryClient();
  const generation = transportGeneration();
  useEffect(() => {
    if (!node) return;
    // All columns fetch the same first page, including the Duty stacks.
    // Let a pending page finish instead of cancelling pagination.
    const timer = window.setInterval(() => {
      if (document.visibilityState !== "visible") return;
      void client.refetchQueries(
        { queryKey: ["kanban", generation, node], type: "active" },
        { cancelRefetch: false },
      );
    }, 5000);
    return () => window.clearInterval(timer);
  }, [client, generation, node]);
  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-auto px-4 py-5 md:px-6">
      <h1 className="mb-4 text-xl font-semibold">{t("kanban")}</h1>
      {node ? (
        <>
          <DutyStacks node={node} open={open} />
          <div className="grid gap-3 md:grid-cols-[repeat(5,minmax(13rem,1fr))]">
            {columns.map((column) => (
              <CardColumn
                key={column}
                node={node}
                column={column}
                open={open}
              />
            ))}
          </div>
        </>
      ) : (
        <p role="status">{t("nodeUnavailable")}</p>
      )}
    </div>
  );
}

function CardColumn({ node, column, open }: Props & { column: Column }) {
  const { t, locale } = useI18n();
  const client = useQueryClient();
  const scope = [transportGeneration(), node];
  const query = useInfiniteQuery({
    queryKey: ["kanban", ...scope, column],
    initialPageParam: null as number | null,
    queryFn: async ({ pageParam, signal }) => {
      // The five columns share one first request. Older pages belong to one column.
      const board =
        pageParam === null
          ? await client.fetchQuery({
              queryKey: ["kanban-first-page", ...scope],
              staleTime: 0,
              queryFn: ({ signal }) => readKanban(node, signal),
            })
          : await readKanban(node, signal, { column, number: pageParam });
      return board[column];
    },
    getNextPageParam: (page) => page.next_cursor ?? undefined,
    retry: false,
  });
  const cards = new Map(
    query.data?.pages.flatMap((page) =>
      page.cards.map((card) => [card.thread_id, card] as const),
    ),
  );
  return (
    <section
      aria-labelledby={`column-${column}`}
      // Each column is a keyboard destination, including empty columns.
      // eslint-disable-next-line jsx-a11y/no-noninteractive-tabindex
      tabIndex={0}
      className="min-w-0 rounded-lg border border-border bg-muted/30 p-3 focus-visible:outline-ring"
    >
      <h2 id={`column-${column}`} className="mb-3 text-sm font-semibold">
        {t(`kanban_${column}`)}
      </h2>
      {query.isPending && <p role="status">{t("loading")}</p>}
      {query.isError && (
        <Alert
          retry={() =>
            void (query.isFetchNextPageError
              ? query.fetchNextPage()
              : query.refetch())
          }
          retryLabel={t("retry")}
        >
          {query.error.message}
        </Alert>
      )}
      {(!query.isError || query.isFetchNextPageError) && (
        <ul className="grid gap-3">
          {Array.from(cards.values(), (card) => (
            <li
              key={card.thread_id}
              className="grid gap-2 rounded-md border border-border bg-surface p-3"
            >
              <button
                className="grid gap-1 text-left hover:underline"
                onClick={() => open(card)}
              >
                <span className="font-mono text-xs text-muted-foreground">
                  T-{card.number}
                </span>
                <span className="break-words font-medium">{card.title}</span>
              </button>
              <OutcomeBadges card={card} />
              {card.why && <p className="line-clamp-2 text-sm">{card.why}</p>}
              {card.playbooks?.items.length ? (
                <details className="text-sm">
                  <summary className="cursor-pointer">
                    {playbookCardLine(card.playbooks, t)}
                  </summary>
                  <PlaybookPlanPanel plan={card.playbooks} />
                </details>
              ) : null}
              {card.participant_count != null && (
                <p className="text-sm">
                  {t("topMembers")} · {card.participant_count}
                </p>
              )}
              {card.closes_at && (
                <p
                  role="note"
                  className="w-fit rounded border border-border px-2 py-0.5 text-xs"
                >
                  {t("kanbanClosesAt")} ·{" "}
                  <time dateTime={card.closes_at}>
                    {new Date(card.closes_at).toLocaleString(locale)}
                  </time>
                </p>
              )}
              {!!card.interventions?.length && (
                <span
                  className="text-sm font-medium"
                  title={card.interventions.map((item) => item.kind).join(", ")}
                >
                  {t("kanbanInterventions")} · {card.interventions.length}
                </span>
              )}
              {card.capacity_wait && (
                <p
                  role="status"
                  className="w-fit rounded border border-border px-2 py-0.5 text-xs"
                >
                  {t("kanbanCapacityWait")} · {card.capacity_wait}
                </p>
              )}
              {card.has_tainted_deliverables && (
                <p className="w-fit rounded border border-amber-500/40 bg-amber-500/10 px-2 py-0.5 text-xs">
                  {t("kanbanTainted")}
                </p>
              )}
              {card.same_family_judge && (
                <p className="w-fit rounded border border-amber-500/40 bg-amber-500/10 px-2 py-0.5 text-xs">
                  {t("kanbanSameFamilyJudge")}
                </p>
              )}
              {column === "ended" && card.ending && (
                <span className="w-fit rounded border border-border px-2 py-0.5 text-xs">
                  {t(`kanban_${card.ending}`)}
                </span>
              )}
              <div className="grid gap-1 break-words text-xs text-muted-foreground">
                <p>
                  {t("kanbanRequester")} · {card.requester}
                </p>
                <p>
                  {t("kanbanQuestions")} · {card.open_questions}
                </p>
                <p>
                  {t("kanbanApprovals")} · {card.open_approvals}
                </p>
                <p>
                  {t("tasks")} ·{" "}
                  {Object.entries(card.tasks_by_status)
                    .map(([status, count]) => `${t(status)} ${count}`)
                    .join(" · ") || 0}
                </p>
                <p>
                  {t("kanbanChanged")} ·{" "}
                  <time dateTime={card.last_changed_at}>
                    {new Date(card.last_changed_at).toLocaleString(locale)}
                  </time>
                </p>
              </div>
            </li>
          ))}
        </ul>
      )}
      {query.isSuccess && cards.size === 0 && (
        <p className="text-xs text-muted-foreground">{t("kanbanEmpty")}</p>
      )}
      {query.hasNextPage && !query.isError && (
        <Button
          variant="outline"
          size="sm"
          className="mt-3"
          disabled={query.isFetchingNextPage}
          onClick={() => void query.fetchNextPage()}
        >
          {t("kanbanMore")}
        </Button>
      )}
    </section>
  );
}

function DutyStacks({ node, open }: Props) {
  const { t } = useI18n();
  const q = useQuery({
    queryKey: ["kanban-first-page", transportGeneration(), node],
    queryFn: ({ signal }) => readKanban(node, signal),
    retry: false,
  });
  if (q.isError || !q.data?.duty_stacks) return null;
  return (
    <div>
      {Object.entries(q.data.duty_stacks).map(([duty, cards]) => (
        <details key={duty} className="mb-3 rounded border p-2">
          <summary>
            {t("duty")} · {duty} ({cards.length})
          </summary>
          <ul>
            {cards.map((card) => (
              <li key={card.thread_id}>
                <button className="underline" onClick={() => open(card)}>
                  T-{card.number} {card.title}
                </button>{" "}
                · {t("kanban_" + card.column)} <OutcomeBadges card={card} />
              </li>
            ))}
          </ul>
        </details>
      ))}
    </div>
  );
}
