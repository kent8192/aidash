import type { Allowance } from "../api/types";
import { Facts, type Fact } from "../components/patterns";
import { ShareBar } from "../components/share-bar";
import { formatCredits } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { leftFor, shareOf } from "./model";

const text = localized(
  {
    left: "Available for work",
    limit: "Budget cap",
    unlimited: "Unlimited",
    spent: "Settled spend",
    reserved: "In-flight reservation",
    headroom: "Reserved for Goal Judge",
    credits: (amount: string) => `${amount} credits`,
  },
  {
    left: "作業に利用可能な残額",
    limit: "上限",
    unlimited: "上限なし",
    spent: "確定済み利用額",
    reserved: "実行中の予約枠",
    headroom: "ゴール判定用の確保枠",
    credits: (amount) => `${amount} クレジット`,
  },
);

/** One limit, what counts against it and what is left for new work. */
export function AllowanceView({
  allowance,
  judged = true,
}: {
  allowance: Allowance;
  /** Whether part of the limit is kept back for the Goal judge. */
  judged?: boolean;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const amount = (nanocredits: number) =>
    copy.credits(formatCredits(nanocredits, locale));
  const limit = allowance.limit_nanocredits;
  const left = leftFor(allowance, "work");
  const facts: Fact[] = [
    [copy.limit, limit === null ? copy.unlimited : amount(limit), true],
    [copy.spent, amount(allowance.spent_nanocredits), true],
    [copy.reserved, amount(allowance.reserved_nanocredits), true],
  ];
  if (judged)
    facts.push([
      copy.headroom,
      amount(allowance.judge_headroom_nanocredits),
      true,
    ]);
  return (
    <div className="grid min-w-0 gap-3">
      {limit !== null && left !== null && (
        <div className="grid gap-1.5">
          <p className="flex flex-wrap items-baseline justify-between gap-2">
            <span className="text-xs text-muted-foreground">{copy.left}</span>
            <span
              className={
                left > 0
                  ? "font-mono text-[13px] tabular"
                  : "font-mono text-[13px] text-destructive tabular"
              }
            >
              {amount(Math.max(0, left))}
            </span>
          </p>
          <ShareBar
            parts={[
              {
                share: shareOf(allowance.spent_nanocredits, limit),
                tone: "brand",
              },
              {
                share: shareOf(allowance.reserved_nanocredits, limit),
                tone: "warning",
              },
              {
                share: shareOf(allowance.judge_headroom_nanocredits, limit),
                tone: "neutral",
                faded: true,
              },
            ]}
          />
        </div>
      )}
      <Facts items={facts} />
    </div>
  );
}
