import { useQuery } from "@tanstack/react-query";
import { threadGet } from "../generated/aidash";
import { CardOutcome } from "../collaboration/card-outcome";
import { ReviewActions } from "../collaboration/completion-review";
import { useState } from "react";
import { ChevronRight } from "lucide-react";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "../components/ui/popover";
import type { HumanRequest } from "../types";
import type {
  ApprovalCard,
  PendingCompletionReview,
} from "../generated/models";
import { ApprovalCardView } from "../capabilities/approvals";
import { Badge, useI18n } from "../ui";
import { shellCopy } from "./copy";

export type PendingDecision = {
  request: HumanRequest;
  /** The address of the Node whose Thread asked. */
  node: string;
  /** What names the asking Thread, with its Node when the Tenant has several. */
  thread: string;
};

/** Capability approvals addressed to the signed-in approver. */
export type ApprovalInbox = {
  pending?: ApprovalCard[];
  grants?: ApprovalCard[];
  reviews?: PendingCompletionReview[];
  threadByRun?: ReadonlyMap<string, string>;
};

/**
 * Global queue of everything awaiting the signed-in person: human requests,
 * Completion Reviews, capability approvals, and the Run grants they gave
 * and may revoke. Hidden while empty.
 */
export function DecisionQueue({
  decisions,
  humanMore,
  inbox,
  open,
  onOpenChange,
  select,
}: {
  decisions: PendingDecision[];
  humanMore: {
    available: boolean;
    loading: boolean;
    error: boolean;
    load: () => void;
  };
  inbox: ApprovalInbox;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  select: (decision: PendingDecision) => void;
}) {
  const { locale, t } = useI18n();
  const copy = shellCopy[locale];
  const ja = locale === "ja-JP";
  // Ages are measured when the queue opens, keeping render pure.
  const [openedAt, setOpenedAt] = useState(0);
  const approvals = inbox.pending ?? [];
  const grants = inbox.grants ?? [];
  const reviews = inbox.reviews ?? [];
  const waiting = decisions.length + approvals.length + reviews.length;
  if (waiting === 0 && grants.length === 0 && !humanMore.available) return null;
  return (
    <Popover
      open={open}
      onOpenChange={(value) => {
        if (value) setOpenedAt(Date.now());
        onOpenChange(value);
      }}
    >
      <PopoverTrigger className="inline-flex h-[30px] shrink-0 items-center gap-2 rounded-md border border-brand-line bg-brand-soft pl-2.5 pr-1 text-xs font-medium text-foreground transition-colors duration-150 hover:bg-accent aria-expanded:bg-accent">
        <span className="max-sm:sr-only">{copy.decisions}</span>
        <span className="grid h-[22px] min-w-[22px] place-items-center rounded-sm bg-primary px-1.5 font-mono text-xs font-semibold text-primary-foreground tabular">
          {waiting}
        </span>
      </PopoverTrigger>
      <PopoverContent
        align="end"
        className="max-h-[85vh] w-[min(420px,calc(100vw-1.5rem))] overflow-y-auto p-1.5"
      >
        <div className="flex items-center justify-between gap-2 px-2 pb-2 pt-1.5">
          <span className="text-[13px] font-semibold">
            {copy.decisionQueue}
          </span>
          <span className="font-mono text-[11px] text-faint tabular">
            {copy.decisionCount(waiting)}
          </span>
        </div>
        <ul className="flex max-h-[min(60vh,420px)] flex-col gap-px overflow-y-auto">
          {decisions.map((decision) => {
            const minutes = Math.max(
              0,
              Math.floor(
                (openedAt - Date.parse(decision.request.created_at)) / 60_000,
              ),
            );
            return (
              <li key={`${decision.node}/${decision.request.id}`}>
                <button
                  type="button"
                  onClick={() => {
                    onOpenChange(false);
                    select(decision);
                  }}
                  className="group grid w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-2 rounded-md px-2 py-2 text-left transition-colors duration-150 hover:bg-accent"
                >
                  <span className="grid min-w-0 gap-1">
                    <span className="flex min-w-0 items-center gap-2">
                      <Badge value={decision.request.kind} />
                      <span className="truncate font-mono text-[11px] text-faint">
                        {decision.thread || decision.node}
                      </span>
                      <span className="ml-auto shrink-0 font-mono text-[11px] text-faint tabular">
                        {copy.ago(minutes)}
                      </span>
                    </span>
                    <span className="line-clamp-2 text-[13px] text-foreground">
                      {decision.request.prompt}
                    </span>
                  </span>
                  <ChevronRight
                    aria-hidden
                    className="size-3.5 text-faint group-hover:text-foreground"
                  />
                </button>
                <DecisionOutcome threadId={decision.request.thread_id} />
              </li>
            );
          })}
        </ul>
        {humanMore.available && (
          <button
            type="button"
            onClick={humanMore.load}
            disabled={humanMore.loading}
            className="px-2 py-2 text-xs"
          >
            {humanMore.loading ? copy.loading : copy.showMore}
          </button>
        )}
        {humanMore.error && (
          <p role="alert" className="px-2 text-xs">
            {ja
              ? "未回答の依頼を読み込めませんでした。"
              : "Unable to load more requests."}
          </p>
        )}
        {reviews.map((item) => {
          const review = item.outcome_summary.completion_review;
          return (
            <section
              key={item.review_id}
              className="grid gap-2 border-t border-border p-2 text-sm"
            >
              <h3 className="break-words font-medium">
                {t("completionReview")} · {item.node} / {item.title}
              </h3>
              <CardOutcome outcome={item.outcome_summary} />
              {review && review.review_id === item.review_id && (
                <ReviewActions
                  key={review.status}
                  review={review}
                  threadId={item.thread_id}
                />
              )}
            </section>
          );
        })}
        {approvals.length > 0 && (
          <section
            aria-label={ja ? "あなたの承認待ち" : "Approvals awaiting you"}
            className="grid gap-1 border-t border-border px-2 pt-2 text-[13px]"
          >
            <h3 className="text-[11px] font-medium text-faint">
              {ja ? "あなたの承認待ち" : "Approvals awaiting you"}
            </h3>
            {approvals.map((item) => (
              <div key={item.id}>
                <ApprovalCardView item={item} />
                <DecisionOutcome
                  threadId={inbox.threadByRun?.get(item.run_id)}
                />
              </div>
            ))}
          </section>
        )}
        {grants.length > 0 && (
          <section
            aria-label={ja ? "あなたが出した Run grant" : "Run grants you gave"}
            className="grid gap-1 border-t border-border px-2 pt-2 text-[13px]"
          >
            <h3 className="text-[11px] font-medium text-faint">
              {ja ? "あなたが出した Run grant" : "Run grants you gave"}
            </h3>
            {grants.map((item) => (
              <div key={item.id}>
                <ApprovalCardView item={item} />
                <DecisionOutcome
                  threadId={inbox.threadByRun?.get(item.run_id)}
                />
              </div>
            ))}
          </section>
        )}
      </PopoverContent>
    </Popover>
  );
}

// The viewer may decide an approval without being able to read its Thread.
// Fetch a summary only when requested and never retain it after a denied read.
function DecisionOutcome({ threadId }: { threadId?: string }) {
  const { t } = useI18n();
  const [expanded, setExpanded] = useState(false);
  const query = useQuery({
    queryKey: ["thread", threadId],
    queryFn: ({ signal }) => threadGet(threadId ?? "", undefined, { signal }),
    enabled: expanded && !!threadId,
    retry: false,
  });
  if (!threadId) return null;
  const outcome = query.isError ? null : query.data?.outcome_summary;
  return (
    <details
      className="px-2 pb-2 text-xs"
      onToggle={(event) => setExpanded(event.currentTarget.open)}
    >
      <summary className="cursor-pointer text-muted-foreground">
        {t("outcomeSummary")}
      </summary>
      {expanded &&
        (query.isPending ? (
          t("loading")
        ) : outcome ? (
          <CardOutcome outcome={outcome} />
        ) : (
          t("outcomeUnavailable")
        ))}
    </details>
  );
}
