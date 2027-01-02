/** Pure Live preview state, reason and time mapping for the dashboard. */
import { statusOf } from "../api/errors.ts";
import type { CopyKey, StatusTone } from "../ui.tsx";

export type LivePreviewState =
  | "starting"
  | "running"
  | "stale"
  | "stopped"
  | "unknown";

export const livePreviewState = (
  value: string | null | undefined,
): LivePreviewState => {
  switch (value) {
    case "starting":
    case "running":
    case "stale":
    case "stopped":
      return value;
    default:
      return "unknown";
  }
};

export const livePreviewStateKey = (state: LivePreviewState): CopyKey => {
  return `livePreviewState_${state}`;
};
export const livePreviewTone: Record<LivePreviewState, StatusTone> = {
  starting: "neutral",
  running: "success",
  stale: "warning",
  stopped: "neutral",
  unknown: "neutral",
};

/** A Live preview can be viewed while it still serves or is about to serve. */
export const livePreviewIsActive = (state: LivePreviewState): boolean => {
  return state === "starting" || state === "running" || state === "stale";
};

/** Only a serving preview can be shown; "starting" has no port yet. */
export const livePreviewIsViewable = (state: LivePreviewState): boolean => {
  return state === "running" || state === "stale";
};

/** Plain-language reason key for a stopped Live preview. */
export const livePreviewStopReasonKey = (
  reason: string | null | undefined,
): CopyKey => {
  switch (reason) {
    case "idle":
      return "livePreviewStop_idle";
    case "absolute":
      return "livePreviewStop_absolute";
    case "run_cancelled":
      return "livePreviewStop_run_cancelled";
    case "run_authority_revoked":
      return "livePreviewStop_run_authority_revoked";
    case "replaced":
      return "livePreviewStop_replaced";
    case "area_cleaned_up":
      return "livePreviewStop_area_cleaned_up";
    case "start_failed":
      return "livePreviewStop_start_failed";
    case "stopped":
      return "livePreviewStop_stopped";
    default:
      return "livePreviewStop_unknown";
  }
};

/** Seconds until the absolute limit, rounded up and never negative. */
export const remainingSeconds = (expiresAt: string, nowMs: number): number => {
  const expires = Date.parse(expiresAt);
  if (!Number.isFinite(expires)) return 0;
  return Math.max(0, Math.ceil((expires - nowMs) / 1000));
};

export const formatDuration = (totalSeconds: number): string => {
  const seconds = Math.max(0, Math.floor(totalSeconds));
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  const rest = seconds % 60;
  return `${hours}:${String(minutes).padStart(2, "0")}:${String(rest).padStart(2, "0")}`;
};

/** Show Stop only while the server says this viewer can stop the Live preview. */
export const mayStopLivePreview = (
  mayStop: boolean,
  state: LivePreviewState,
): boolean => {
  return mayStop && livePreviewIsActive(state);
};

/** Ticket errors for a Live preview. */
export const livePreviewTicketErrorKey = (error: unknown): CopyKey => {
  const status = statusOf(error);
  if (status === 403) return "filePreviewNoAccessNow";
  if (status === 404) return "livePreviewTicketGone";
  if (status === 409 || status === 503) return "filePreviewPreviewUnavailable";
  return "filePreviewTicketError";
};
