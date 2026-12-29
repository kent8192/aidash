import type { Allowance, UsageAttempt } from "../api/types.ts";
import type { StatusTone } from "../ui.tsx";

export const attemptTone: Record<UsageAttempt["state"], StatusTone> = {
  dispatched: "warning",
  unknown: "warning",
  completed: "success",
  rejected: "neutral",
};
/**
 * What may still be spent; `null` means no limit is set. Reservations count
 * until they settle, and only a judgment may use the Goal judge's headroom.
 */
export function leftFor(
  allowance: Allowance,
  purpose: UsageAttempt["purpose"],
): number | null {
  if (allowance.limit_nanocredits === null) return null;
  const left =
    allowance.limit_nanocredits -
    allowance.spent_nanocredits -
    allowance.reserved_nanocredits;
  return purpose === "judgment"
    ? left
    : left - allowance.judge_headroom_nanocredits;
}
/** The part of a limit that `amount` takes up, for a bar that cannot overflow. */
export function shareOf(amount: number, limit: number): number {
  return limit > 0 ? Math.min(1, Math.max(0, amount / limit)) : 0;
}
/** Whether an attempt still holds its reservation: nobody knows its cost yet. */
function isReserved({ state }: UsageAttempt): boolean {
  return state === "dispatched" || state === "unknown";
}
/** Attempts whose final cost is not known yet come first, newest first. */
export function orderAttempts(attempts: UsageAttempt[]): UsageAttempt[] {
  return [...attempts].sort(
    (left, right) =>
      Number(isReserved(right)) - Number(isReserved(left)) ||
      right.created_at.localeCompare(left.created_at),
  );
}
