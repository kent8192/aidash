/**
 * Bundled model-free Report Duty router Script tool (`aidash.reports.report-router@1.0.0`).
 *
 * Contract: JSON on stdin -> JSON on stdout. Uses zero model calls, zero shell,
 * zero external services, and zero Agent calls (#1868 d15-d18).
 */

import {
  type CompactReportSnapshot,
  diffSnapshots,
  type PaceAlert,
  type RouterScope,
  type SnapshotChange,
} from "../logic.ts";

export interface ReportRouterInput {
  previous_snapshot?: CompactReportSnapshot | null;
  current_snapshot: CompactReportSnapshot;
  scope: RouterScope;
  check_pace?: boolean;
  now?: string;
  report_link?: string;
}

export interface BellNotification {
  channel: "bell";
  title: string;
  body: string;
  link: string;
}

export interface ReportRouterOutput {
  should_notify: boolean;
  notifications: BellNotification[];
  changes: SnapshotChange[];
  pace_alerts: PaceAlert[];
  summary: string;
  uses_model: false;
}

function sanitizeLink(raw: string | undefined): string {
  if (!raw || typeof raw !== "string") return "/apps/reports";
  const trimmed = raw.trim();
  if (trimmed.startsWith("/") && !trimmed.startsWith("//")) {
    return trimmed;
  }
  return "/apps/reports";
}

export function routeReport(input: ReportRouterInput): ReportRouterOutput {
  if (!input || typeof input !== "object" || !input.current_snapshot) {
    throw new Error("report-router requires 'current_snapshot'.");
  }
  const scope: RouterScope =
    input.scope && typeof input.scope === "object"
      ? input.scope
      : { mode: "all_followed" };
  if (scope.mode !== "all_followed" && scope.mode !== "selected") {
    throw new Error(`Invalid scope.mode: ${String(scope.mode)}`);
  }

  const diff = diffSnapshots(
    input.previous_snapshot ?? null,
    input.current_snapshot,
    scope,
    { checkPace: Boolean(input.check_pace) },
  );

  const notifications: BellNotification[] = [];
  if (diff.should_notify) {
    const count = diff.changes.length + diff.pace_alerts.length;
    const noun = count === 1 ? "change" : "changes";
    const title =
      diff.changes.length === 0 && diff.pace_alerts.length > 0
        ? `KGI pace alert (${diff.pace_alerts.length})`
        : `Report updated (${count} ${noun})`;
    notifications.push({
      channel: "bell",
      title,
      body: diff.summary,
      link: sanitizeLink(input.report_link),
    });
  }

  return {
    should_notify: diff.should_notify,
    notifications,
    changes: diff.changes,
    pace_alerts: diff.pace_alerts,
    summary: diff.summary,
    uses_model: false,
  };
}

async function readStdinText(): Promise<string> {
  const chunks: Uint8Array[] = [];
  const reader = Deno.stdin.readable.getReader();
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      if (value) chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }
  const total = chunks.reduce((sum, c) => sum + c.byteLength, 0);
  const merged = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    merged.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return new TextDecoder().decode(merged);
}

if (import.meta.main) {
  try {
    const raw = await readStdinText();
    const input = JSON.parse(raw || "{}") as ReportRouterInput;
    const output = routeReport(input);
    console.log(JSON.stringify(output));
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    console.error(JSON.stringify({ error: message, uses_model: false }));
    Deno.exit(1);
  }
}
