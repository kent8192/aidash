import type { Spending, UsageAttempt } from "../api/types.ts";
import { formatCredits } from "../format.ts";
import type { Locale, StatusTone } from "../ui.tsx";

export const attemptTone: Record<UsageAttempt["state"], StatusTone> = {
  dispatched: "warning",
  unknown: "warning",
  completed: "success",
  rejected: "neutral",
};

type CostWords = {
  credits: (amount: string) => string;
  included: string;
  unknown: string;
  calls: (count: number) => string;
};
/** What stands in place of an amount, the same wherever a cost is shown. */
export const costWords: Record<Locale, CostWords> = {
  "en-US": {
    credits: (amount) => `${amount} credits`,
    included: "Included in plan",
    unknown: "Unknown",
    calls: (count) => (count === 1 ? "1 call" : `${count} calls`),
  },
  "ja-JP": {
    credits: (amount) => `${amount} クレジット`,
    included: "契約内",
    unknown: "不明",
    calls: (count) => `${count} 件`,
  },
};

/**
 * The cost of one call. A dash stands for a call that is still in flight, or a
 * turn whose requests carry the cost. A lost answer may have cost something, so
 * it is unknown, as the sums count it.
 */
export const attemptCost = (
  { payment, state, actual_nanocredits: actual }: UsageAttempt,
  locale: Locale,
): string => {
  const words = costWords[locale];
  if (actual !== null) return formatCredits(actual, locale);
  if (state === "rejected") return formatCredits(0, locale);
  if (state === "dispatched") return "—";
  if (payment === "included") return words.included;
  // The requests of a `per_request` turn carry its cost, each on its own.
  return payment === "metered" ? words.unknown : "—";
};
/**
 * What calls cost together, in one line. Without any known cost it names the
 * calls that have none, and does not claim that they were free.
 */
export const spendingLine = (
  { spent_nanocredits, included_calls, unknown_cost_calls }: Spending,
  locale: Locale,
): string => {
  const words = costWords[locale];
  const uncounted = (
    [
      [words.included, included_calls],
      [words.unknown, unknown_cost_calls],
    ] as const
  )
    .filter(([, count]) => count > 0)
    .map(([label, count]) => `${label}: ${words.calls(count)}`);
  return [
    ...(spent_nanocredits > 0 || uncounted.length === 0
      ? [words.credits(formatCredits(spent_nanocredits, locale))]
      : []),
    ...uncounted,
  ].join(" · ");
};

/** Whether a receipt may still tell what an attempt cost. */
const isOpen = ({ state }: UsageAttempt): boolean => {
  return state === "dispatched" || state === "unknown";
};
/** Attempts that no receipt has settled yet come first, newest first. */
export const orderAttempts = (attempts: UsageAttempt[]): UsageAttempt[] => {
  return [...attempts].sort(
    (left, right) =>
      Number(isOpen(right)) - Number(isOpen(left)) ||
      right.created_at.localeCompare(left.created_at),
  );
};
