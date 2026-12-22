/**
 * Bundled Watcher of a Report Duty (aidash.reports.report-clock@1.0.0).
 *
 * Once a day it reports that the day's check is due, and the Duty's Router does
 * the check. A time Trigger cannot do this: its tick starts an Agent Task and
 * never reaches the Router (#1868 d17). Reads nothing and calls nothing.
 */

export function dueChecks(now: Date): Array<Record<string, string>> {
  return [{ kind: "daily_pace_check", at: now.toISOString() }];
}

if (import.meta.main) {
  console.log(JSON.stringify(dueChecks(new Date())));
}
