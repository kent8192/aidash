import { useIsMutating, useQuery } from "@tanstack/react-query";
import {
  useEffect,
  useRef,
  useState,
  type ReactElement,
  type ReactNode,
} from "react";
import { toast } from "sonner";
import { queries } from "../api/queries";
import type { Approval } from "../api/types";
import { approvalWords } from "../approvals/copy";
import { Decision } from "../approvals/decision";
import { decisionOf } from "../approvals/model";
import { Alert, Dot, Hint, Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime, formatRelative } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import { ContinueAnswer, JudgeAnswer, RunAnswer } from "./answers";
import { cardNamed, type Card } from "./attention-model";
import { BudgetAnswer } from "./budget-answer";
import { useTask } from "./context";
import { answerKey } from "./model";
import { useAttention } from "./use-attention";

const text = localized(
  {
    label: "Waiting for you",
    kinds: {
      judge_question: "The Goal judge needs an answer",
      run_question: (name: string) => `${name} asks`,
      limit: "Limit reached",
      paused: "This Task waits for you",
      budget: "Budget used up",
    },
    more: (count: number) => `${count} more`,
    next: "Next",
    gone: "This was settled while you had it open.",
    withdrawn: "It was withdrawn, so there is nothing left to decide.",
    close: "Close",
    settledBefore: "What you came for has been settled meanwhile.",
    unread: "What waits for you here could not be read.",
  },
  {
    label: "あなたの対応待ち",
    kinds: {
      judge_question: "ゴール判定からの質問",
      run_question: (name) => `${name} からの質問`,
      limit: "上限に到達",
      paused: "このタスクは返答を待っています",
      budget: "予算を使い切りました",
    },
    more: (count) => `残り ${count} 件`,
    next: "次へ",
    gone: "開いている間に決着しました。",
    withdrawn: "取り下げられたため、判断することはありません。",
    close: "閉じる",
    settledBefore: "お探しの項目は、すでに決着しています。",
    unread: "対応が必要なものを読み込めませんでした。",
  },
);

/** How long the server may take to wake what an answer released. */
const RELEASE_MS = 15_000;
/** Too short to notice, and longer than the gap in a double click. */
const SETTLE_MS = 500;

/**
 * What the Task waits for, one thing at a time, right above the message box.
 * `named` is what the person came for, by the id that the Inbox gave it.
 */
export function AttentionCards({ named }: { named?: string }) {
  const copy = useCopy(text);
  const { task } = useTask();
  const now = useNow(5_000);
  const { cards: all, complete, retry } = useAttention();
  const answering = useIsMutating({ mutationKey: answerKey(task.id) }) > 0;
  const box = useRef<HTMLDivElement>(null);
  const [held, setHeld] = useState<Card>();
  /** Whether the person did anything with the card they have in front. */
  const [touched, setTouched] = useState(false);
  const [reached, setReached] = useState<string>();
  const [answered, setAnswered] = useState<{ key: string; at: number }>();
  const hold = (card: Card | undefined) => {
    setHeld(card);
    setTouched(false);
  };

  if (answered && !all.some(({ key }) => key === answered.key))
    setAnswered(undefined);
  // What was answered stays away while the Runs behind it wake up.
  const cards = all.filter(
    ({ key }) => key !== answered?.key || now - answered.at > RELEASE_MS,
  );
  const wanted = named === reached ? undefined : cardNamed(cards, named);
  if (wanted) setReached(named);
  const front = wanted ?? held;
  const live = cards.find(({ key }) => key === front?.key);
  // A card that someone settles meanwhile must not make room for another one
  // right under the pointer, or take a half-written answer with it.
  const gone = !live && touched && held !== undefined;
  const shown = live ?? (gone ? held : cards[0]);
  if (shown?.key !== held?.key) hold(shown);

  const finish = (done?: string) => {
    if (done) toast.success(done);
    if (shown) setAnswered({ key: shown.key, at: Date.now() });
    hold(undefined);
    box.current?.focus();
  };
  const next = () => {
    const at = cards.findIndex(({ key }) => key === shown?.key);
    hold(cards[(at + 1) % cards.length]);
  };
  const others = cards.length - (live ? 1 : 0);
  const missed =
    named !== undefined && named !== reached && complete && !wanted;
  return (
    <div
      ref={box}
      tabIndex={-1}
      className="max-h-[min(30rem,55dvh)] shrink-0 overflow-y-auto border-t border-border bg-surface px-4 outline-none empty:hidden md:px-6"
    >
      {(retry || missed || shown) && (
        <div className="grid min-w-0 gap-3 py-3">
          {retry && <Alert retry={retry}>{copy.unread}</Alert>}
          {missed && <Hint role="status">{copy.settledBefore}</Hint>}
          {shown && (
            <CardFrame
              key={shown.key}
              card={shown}
              touch={() => setTouched(true)}
              others={
                others > 0 && (
                  <span className="ml-auto flex items-center gap-1.5">
                    <span className="text-xs text-faint">
                      {copy.more(others)}
                    </span>
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      onClick={next}
                    >
                      {copy.next}
                    </Button>
                  </span>
                )
              }
              gone={gone && !answering}
              close={() => finish()}
            >
              <Answer card={shown} finish={finish} />
            </CardFrame>
          )}
        </div>
      )}
    </div>
  );
}

function Answer({
  card,
  finish,
}: {
  card: Card;
  finish: (done?: string) => void;
}): ReactElement {
  switch (card.kind) {
    case "decision":
      return <Decision approval={card.approval} finish={finish} />;
    case "judge_question":
      return <JudgeAnswer asked={card.asked} finish={finish} />;
    case "run_question":
      return <RunAnswer asked={card.asked} finish={finish} />;
    case "paused":
      return <ContinueAnswer used={card.used} finish={finish} />;
    case "budget":
      return <BudgetAnswer finish={finish} />;
  }
}

function useTitle(card: Card): string {
  const copy = useCopy(text);
  const words = useCopy(approvalWords);
  const { runName } = useTask();
  switch (card.kind) {
    case "decision":
      return words.decision[decisionOf(card.approval) ?? "outcome"];
    case "judge_question":
      return copy.kinds.judge_question;
    case "run_question":
      return copy.kinds.run_question(
        card.asked.author_kind === "run" ? runName(card.asked.author_id) : "",
      );
    case "paused":
      return card.used.judgments || card.used.reviews
        ? copy.kinds.limit
        : copy.kinds.paused;
    case "budget":
      return copy.kinds.budget;
  }
}

function CardFrame({
  card,
  others,
  gone,
  touch,
  close,
  children,
}: {
  card: Card;
  others: ReactNode;
  /** Whether it was settled while the person had it open. */
  gone: boolean;
  touch: () => void;
  close: () => void;
  children: ReactNode;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const now = useNow(30_000);
  const title = useTitle(card);
  // A click that was meant for what stood here a moment ago does nothing.
  const [settled, setSettled] = useState(false);
  useEffect(() => {
    const timer = setTimeout(() => setSettled(true), SETTLE_MS);
    return () => clearTimeout(timer);
  }, []);
  return (
    <section aria-label={title} className="grid min-w-0 gap-3">
      <header className="flex min-h-7 flex-wrap items-center gap-x-2.5 gap-y-1">
        <Dot tone="warning" />
        <h2 role="status" className="text-[13px] font-semibold">
          {title}
        </h2>
        <time
          dateTime={card.since}
          title={formatDateTime(card.since, locale)}
          className="text-[11px] text-faint"
        >
          {formatRelative(card.since, now, locale)}
        </time>
        {others}
      </header>
      {gone && (
        <Notice role="status" tone="warning">
          <p>
            {copy.gone}
            {card.kind === "decision" && <Became approval={card.approval} />}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="mt-2"
            onClick={close}
          >
            {copy.close}
          </Button>
        </Notice>
      )}
      <fieldset
        aria-label={copy.label}
        disabled={!settled || gone}
        onPointerDown={touch}
        onFocus={touch}
        className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-3"
      >
        {children}
      </fieldset>
    </section>
  );
}

/** What someone else decided about a call. */
function Became({ approval }: { approval: Approval }) {
  const copy = useCopy(text);
  const words = useCopy(approvalWords);
  const { workspace } = useWorkspace();
  const now = useQuery(queries.approvals(workspace.id)).data?.find(
    ({ id }) => id === approval.id,
  );
  return (
    <>
      {" "}
      {!now
        ? copy.withdrawn
        : now.kind === "consent"
          ? words.consent[now.status]
          : words.operation[now.state]}
    </>
  );
}
