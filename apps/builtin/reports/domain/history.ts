/**
 * Who wrote each part of a Record, read from its version history (#1868 d7-d10).
 *
 * A merge patch keeps the fields it does not name, so the newest version's
 * writer is not the writer of every value in it. Every decision about authority
 * asks for the version that last changed the field it relies on.
 *
 * Pure: no I/O, no clock, no model.
 */

/** One immutable Record Version as the App API returns it. */
export interface RecordVersionRow {
  version: number;
  changeKind: "inserted" | "updated" | "deleted" | "restored";
  data: Record<string, unknown>;
  changedFields: string[];
  changedBy: string | null;
  changedAt: string;
  runId: string | null;
  appVersionId: string | null;
  scriptToolVersion: string | null;
}

export type WriterKind = "person" | "script_tool" | "model" | "unknown";

export interface Author {
  kind: WriterKind;
  id: string;
  version: number;
  changedAt: string;
  /** The write went through the Reports app, which checks authority first. */
  viaReports: boolean;
  scriptToolVersion: string | null;
}

/**
 * App Version ids of the built-in Reports releases, as the server derives them
 * (`builtin_version_id` in `server/src/apps/tenant_apps/builtins.rs`). Append
 * one for each release: a Record written through an older release stays proven.
 */
export const REPORTS_APP_VERSION_IDS: ReadonlySet<string> = new Set([
  "ea37ac93-5a79-47c3-8b5e-7e1791c13443",
]);

const UNKNOWN_AUTHOR: Author = {
  kind: "unknown",
  id: "",
  version: 0,
  changedAt: "",
  viaReports: false,
  scriptToolVersion: null,
};

export function authorOfVersion(row: RecordVersionRow): Author {
  const id = row.changedBy?.trim() ?? "";
  const script = row.scriptToolVersion?.trim() || null;
  const run = row.runId?.trim() || null;
  let kind: WriterKind;
  if (!id) kind = "unknown";
  else if (script) kind = "script_tool";
  // A Run output without a Script tool version is a model's (#1868 d10).
  else if (run) kind = "model";
  else kind = "person";
  return {
    kind,
    id,
    version: row.version,
    changedAt: row.changedAt,
    viaReports:
      kind === "person" &&
      row.appVersionId !== null &&
      REPORTS_APP_VERSION_IDS.has(row.appVersionId.toLowerCase()),
    scriptToolVersion: script,
  };
}

/**
 * The writer of `field`'s current value. `versions` is newest first. A gap in
 * the history, or history that ends before the change, gives an unknown author.
 */
export function fieldAuthor(
  versions: readonly RecordVersionRow[],
  field: string,
): Author {
  let expected: number | null = null;
  for (const row of versions) {
    if (expected !== null && row.version !== expected) return UNKNOWN_AUTHOR;
    if (row.changeKind === "inserted") return authorOfVersion(row);
    if (row.changeKind === "updated" && row.changedFields.includes(field)) {
      return authorOfVersion(row);
    }
    expected = row.version - 1;
  }
  return UNKNOWN_AUTHOR;
}

export function fieldAuthors(
  versions: readonly RecordVersionRow[],
  fields: readonly string[],
): Author[] {
  return fields.map((field) => fieldAuthor(versions, field));
}

/** The history up to and including `version`, or null when it is not retained. */
export function historyAt(
  versions: readonly RecordVersionRow[],
  version: number,
): RecordVersionRow[] | null {
  const start = versions.findIndex((row) => row.version === version);
  return start < 0 ? null : versions.slice(start);
}

/**
 * The versions written after `version`, oldest first, or null when the history
 * has a gap there and "nothing changed since" cannot be shown.
 */
export function versionsAfter(
  versions: readonly RecordVersionRow[],
  version: number,
): RecordVersionRow[] | null {
  const later: RecordVersionRow[] = [];
  let expected = version + 1;
  for (const row of [...versions].reverse()) {
    if (row.version <= version) continue;
    if (row.version !== expected) return null;
    later.push(row);
    expected += 1;
  }
  return later;
}
