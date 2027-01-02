import { scaleLinear } from "d3";
import type {
  MonitoringToolFailure,
  RunAlert,
  WorkspaceMonitoring,
} from "../api/types.ts";

/** How far back the screen looks, in minutes. */
export const windows = ["60", "360", "1440"] as const;
export type Window = (typeof windows)[number];
export const DEFAULT_WINDOW: Window = "360";

/** What somebody has seen already comes last; the server orders the rest. */
export const orderAlerts = (alerts: readonly RunAlert[]): RunAlert[] => {
  return [...alerts].sort(
    (left, right) => Number(left.acknowledged) - Number(right.acknowledged),
  );
};

/**
 * Whether the window starts before changes of state were recorded: `never`
 * when none was so far, or since when.
 */
export const missingBefore = ({
  generated_at,
  window_minutes,
  transitions_recorded_from: since,
}: Pick<
  WorkspaceMonitoring,
  "generated_at" | "window_minutes" | "transitions_recorded_from"
>): "never" | { since: string } | null => {
  if (since === null) return "never";
  const start = Date.parse(generated_at) - window_minutes * 60_000;
  return Date.parse(since) > start ? { since } : null;
};

/** The tools that fail most come first; between equals, the busier one. */
export const orderFailures = (
  tools: readonly MonitoringToolFailure[],
): MonitoringToolFailure[] => {
  return [...tools].sort(
    (left, right) =>
      right.failure_rate - left.failure_rate ||
      right.failed_calls - left.failed_calls ||
      right.total_calls - left.total_calls ||
      left.tool_name.localeCompare(right.tool_name),
  );
};

/** A round end for an axis that starts at zero, and its lines on the way. */
export const axisFor = (
  highest: number,
  whole: boolean,
): { top: number; ticks: number[] } => {
  const scale = scaleLinear()
    .domain([0, highest > 0 ? highest : 1])
    .nice(4);
  const ticks = scale
    .ticks(4)
    .filter((tick) => !whole || Number.isInteger(tick));
  return { top: scale.domain()[1], ticks };
};

/** How far apart the names of columns are, in minutes. */
const strides = [10, 20, 30, 60, 120, 180, 240, 360, 720, 1440, 2880];
/**
 * Which columns are named: those that begin at a round time, as many as have
 * room beside each other.
 */
export const namedColumns = (
  buckets: readonly { bucket_start: string; bucket_end: string }[],
  columnWidth: number,
  nameWidth: number,
): number[] => {
  if (buckets.length === 0 || columnWidth <= 0) return [];
  const starts = buckets.map(({ bucket_start }) => new Date(bucket_start));
  const minutes =
    (Date.parse(buckets[0].bucket_end) - starts[0].getTime()) / 60_000;
  const stride =
    strides.find((span) => (span / minutes) * columnWidth >= nameWidth) ??
    Infinity;
  return starts.flatMap((start, at) => {
    const minute = start.getTime() / 60_000 - start.getTimezoneOffset();
    const middle = (at + 0.5) * columnWidth;
    const hasRoom = middle + nameWidth / 2 <= buckets.length * columnWidth;
    return minute % stride === 0 && hasRoom ? [at] : [];
  });
};

/** Values that have nothing on either side, where a line has no length. */
export const lonely = (values: readonly (number | null)[]): number[] => {
  return values.flatMap((value, at) =>
    value !== null &&
    (values[at - 1] ?? null) === null &&
    (values[at + 1] ?? null) === null
      ? [at]
      : [],
  );
};
