// The administration endpoint shares the operator's report. Accept only
// bounded numeric fields. A malformed measurement must never look like zero.
function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function object(value: unknown) {
  if (!record(value)) throw new Error("Invalid cache report");
  return value;
}

function count(value: unknown) {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0)
    throw new Error("Invalid count");
  return value;
}

function ratio(value: unknown) {
  if (value === null) return null;
  if (
    typeof value !== "number" ||
    !Number.isFinite(value) ||
    value < 0 ||
    value > 1
  )
    throw new Error("Invalid ratio");
  return value;
}

function rate(value: unknown) {
  const item = object(value);
  const { verdict } = item;
  if (verdict !== "pass" && verdict !== "miss" && verdict !== "insufficient")
    throw new Error("Invalid verdict");
  return {
    numerator: count(item.numerator),
    denominator: count(item.denominator),
    unknown: count(item.unknown),
    rate: ratio(item.rate),
    lowerBound: ratio(item.lower_bound),
    upperBound: ratio(item.upper_bound),
    verdict,
  };
}

function entries<T>(value: unknown, read: (v: unknown) => T): [string, T][] {
  return Object.entries(object(value)).map(([label, entry]) => [
    label,
    read(entry),
  ]);
}

function group(value: unknown) {
  const item = object(value);
  return {
    attempts: count(item.attempts),
    diagnostics: count(item.diagnostics),
    rejected: count(item.pre_dispatch_rejections),
    coverage: ratio(item.coverage),
    hit: rate(item.hit),
    previous_input:
      item.previous_input === undefined ? null : rate(item.previous_input),
    reuse: rate(item.reuse),
    preservation: rate(item.preservation),
    causes: entries(item.causes, count),
    lost: new Map(entries(item.lost_tokens, count)),
    unknownLoss: count(item.unknown_loss),
    uncertainOutput:
      item.uncertain_output_tokens === null
        ? null
        : count(item.uncertain_output_tokens),
    summaryBytes:
      item.summary_bytes === null ? null : count(item.summary_bytes),
  };
}

export function readCacheReport(value: unknown) {
  const item = object(value);
  return {
    overall: group(item.overall),
    byPurpose: entries(item.by_purpose, group),
    byModel: entries(item.by_model, group),
    byAgent: entries(item.by_agent, group),
    byRun: entries(item.by_run, group),
  };
}

export type CacheReport = ReturnType<typeof readCacheReport>;
