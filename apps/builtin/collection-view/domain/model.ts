/**
 * What a Placement configures, what the App API returns, and the rules that
 * read and write values inside a Record. No I/O here.
 */

import { AppApiError } from "../lib/app_api.ts";

export type ValueType = "text" | "number" | "integer" | "boolean" | "datetime";
export type ViewKind = "table" | "board" | "form" | "aggregate";
export type AggregateOp = "count" | "sum" | "avg" | "min" | "max";

export interface FieldConfig {
  field: string;
  label?: string;
  value_type?: ValueType;
}

export interface SortSpec {
  field: string;
  value_type: ValueType;
  direction: "asc" | "desc";
}

export interface BoardSettings {
  column_field: string;
  columns?: string[];
  title_field?: string;
  subtitle_field?: string;
  allow_unknown_column?: boolean;
}

export interface FormFieldConfig {
  field: string;
  label?: string;
  value_type?: ValueType;
  input_type?:
    | "text"
    | "textarea"
    | "number"
    | "checkbox"
    | "datetime-local"
    | "select";
  required?: boolean;
  options?: string[];
  placeholder?: string;
  default_value?: unknown;
}

export interface FormSettings {
  title?: string;
  submit_label?: string;
  fields: FormFieldConfig[];
}

export interface GroupBySpec {
  field: string;
  value_type: ValueType;
}

export interface AggregateSpec {
  name: string;
  op: AggregateOp;
  field?: string;
  value_type?: ValueType;
}

export interface AggregateSettings {
  group_by?: GroupBySpec[];
  aggregates: AggregateSpec[];
  display?: "numbers" | "bars";
  include_zero_skipped?: boolean;
}

export interface PlacementConfig {
  view: ViewKind;
  collection: string;
  title?: string;
  fields?: Array<string | FieldConfig>;
  filter?: Record<string, unknown>;
  sort?: SortSpec[];
  page_size?: number;
  board?: BoardSettings;
  form?: FormSettings;
  aggregate?: AggregateSettings;
}

export interface PlacementEnvelope {
  placementId?: string;
  node: string;
  name?: string;
  settings: PlacementConfig;
}

export interface RecordItem {
  id: string;
  collectionId: string;
  version: number;
  data: Record<string, unknown>;
  createdBy: string;
  createdAt: string;
  updatedBy: string;
  updatedAt: string;
  deletedAt?: string | null;
}

export interface RecordPage {
  records: RecordItem[];
  total: number;
  limit: number;
  offset: number;
}

export interface AggregateRow {
  groups: Record<string, unknown>;
  totalCount: number;
  values: Record<string, unknown>;
  skipped: Record<string, number>;
}

export const EMPTY_COLUMN_SENTINEL = "__empty__";
const FORBIDDEN_PATH_SEGMENTS = new Set([
  "__proto__",
  "constructor",
  "prototype",
]);

export function isPlainObject(
  value: unknown,
): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function splitFieldPath(path: string): string[] {
  const segments = path.split(".");
  for (const seg of segments) {
    if (!seg || FORBIDDEN_PATH_SEGMENTS.has(seg)) {
      throw new AppApiError(`Invalid field path: ${path}`, "INVALID", 400);
    }
  }
  return segments;
}

export function getNestedValue(
  obj: Record<string, unknown> | null | undefined,
  path: string,
): unknown {
  if (!obj) return undefined;
  const segments = path.split(".");
  let current: unknown = obj;
  for (const seg of segments) {
    if (FORBIDDEN_PATH_SEGMENTS.has(seg)) return undefined;
    if (!isPlainObject(current) || !(seg in current)) {
      return undefined;
    }
    current = current[seg];
  }
  return current;
}

/**
 * Sets a value at a dot-separated path inside an RFC 7396 Merge Patch object,
 * leaving unrelated sibling keys untouched so unknown fields survive updates.
 */
export function setMergePatchPath(
  target: Record<string, unknown>,
  path: string,
  value: unknown,
): void {
  const segments = splitFieldPath(path);
  let cursor: Record<string, unknown> = target;
  for (let i = 0; i < segments.length - 1; i++) {
    const seg = segments[i];
    const existing = cursor[seg];
    if (isPlainObject(existing)) {
      cursor = existing;
    } else {
      const next: Record<string, unknown> = Object.create(null);
      cursor[seg] = next;
      cursor = next;
    }
  }
  cursor[segments[segments.length - 1]] = value;
}

export function buildMergePatch(
  path: string,
  value: unknown,
): Record<string, unknown> {
  const patch: Record<string, unknown> = {};
  setMergePatchPath(patch, path, value);
  return toPlainJsonObject(patch);
}

export function toPlainJsonObject(
  value: Record<string, unknown>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(value)) {
    if (FORBIDDEN_PATH_SEGMENTS.has(k)) continue;
    out[k] = isPlainObject(v) ? toPlainJsonObject(v) : v;
  }
  return out;
}

export function formatCellValue(value: unknown): string {
  if (value === undefined || value === null) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") {
    return String(value);
  }
  return JSON.stringify(value);
}

export function formatInputValue(value: unknown): string {
  if (value === undefined || value === null) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") {
    return String(value);
  }
  return JSON.stringify(value);
}

/** The type a value already has, for a field whose settings name none. */
export function inferValueType(value: unknown): ValueType | undefined {
  if (typeof value === "boolean") return "boolean";
  if (typeof value === "number") return "number";
  return undefined;
}

/** Forms submit line breaks as CRLF. */
export function withoutCarriageReturns(text: string): string {
  return text.replace(/\r\n?/g, "\n");
}

export function formatErrorDetails(details: unknown): string {
  if (details === undefined || details === null) return "";
  if (typeof details === "string") return details;
  return JSON.stringify(details);
}

export function normalizeFields(
  configured: Array<string | FieldConfig> | undefined,
  records: RecordItem[],
): FieldConfig[] {
  if (configured && configured.length > 0) {
    return configured.map((entry) =>
      typeof entry === "string" ? { field: entry, label: entry } : entry,
    );
  }
  const seen = new Set<string>();
  for (const rec of records) {
    if (!isPlainObject(rec.data)) continue;
    for (const key of Object.keys(rec.data)) {
      if (!FORBIDDEN_PATH_SEGMENTS.has(key)) seen.add(key);
    }
  }
  return [...seen].sort().map((field) => ({ field, label: field }));
}

// What a Collection's datetime rule accepts.
const RFC3339_RE =
  /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})$/i;
/** A date picker shows nothing for any other value, and would clear it. */
export const DATE_PICKER_RE =
  /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(:\d{2}(\.\d{1,3})?)?)?$/;

export function coerceFieldValue(
  raw: string,
  valueType: ValueType | undefined,
  treatEmptyAsNull = true,
): unknown {
  if (valueType === "boolean") {
    const normalized = raw.trim().toLowerCase();
    if (normalized === "" && treatEmptyAsNull) return null;
    if (["true", "1", "yes", "on"].includes(normalized)) return true;
    if (["false", "0", "no", "off"].includes(normalized)) return false;
    throw new AppApiError(`Invalid boolean value: ${raw}`, "INVALID", 400);
  }
  if (raw === "" && treatEmptyAsNull) {
    return null;
  }
  switch (valueType) {
    case "integer": {
      if (!/^-?\d+$/.test(raw.trim())) {
        throw new AppApiError(`Invalid integer value: ${raw}`, "INVALID", 400);
      }
      const parsed = Number(raw.trim());
      if (!Number.isSafeInteger(parsed)) {
        throw new AppApiError(`Integer out of range: ${raw}`, "INVALID", 400);
      }
      return parsed;
    }
    case "number": {
      const parsed = Number(raw.trim());
      if (raw.trim() === "" || !Number.isFinite(parsed)) {
        throw new AppApiError(`Invalid number value: ${raw}`, "INVALID", 400);
      }
      return parsed;
    }
    case "datetime": {
      const time = raw.trim();
      if (!RFC3339_RE.test(time) || Number.isNaN(Date.parse(time))) {
        throw new AppApiError(
          `A time needs a date, a time and a time zone, as in 2026-12-24T13:45:00Z: ${raw}`,
          "INVALID",
          400,
        );
      }
      return time;
    }
    case "text":
    default:
      return raw;
  }
}

export function parseNonNegativeInt(raw: string | null, fallback = 0): number {
  if (raw === null || raw.trim() === "") return fallback;
  if (!/^\d+$/.test(raw.trim())) return fallback;
  const parsed = Number(raw.trim());
  return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : fallback;
}

export function parseExpectedVersion(raw: unknown): number {
  if (typeof raw === "number" && Number.isSafeInteger(raw) && raw >= 1) {
    return raw;
  }
  if (typeof raw === "string" && /^\d+$/.test(raw.trim())) {
    const parsed = Number(raw.trim());
    if (Number.isSafeInteger(parsed) && parsed >= 1) {
      return parsed;
    }
  }
  throw new AppApiError(
    "A valid positive integer expected_version is required.",
    "INVALID",
    400,
  );
}

export function columnKeyFromValue(value: unknown): string {
  if (value === undefined || value === null || value === "") {
    return EMPTY_COLUMN_SENTINEL;
  }
  return formatCellValue(value);
}

export function columnLabelFromKey(key: string): string {
  return key === EMPTY_COLUMN_SENTINEL ? "Unassigned" : key;
}

/** Whether the board shows and accepts columns its settings do not list. */
export function allowsUnknownColumns(board: BoardSettings): boolean {
  const configured = board.columns ?? [];
  return configured.length === 0 || board.allow_unknown_column === true;
}

export function deriveBoardColumns(
  board: BoardSettings,
  records: RecordItem[],
): string[] {
  const ordered: string[] = [];
  const seen = new Set<string>();
  for (const col of board.columns ?? []) {
    const key = col === "" ? EMPTY_COLUMN_SENTINEL : col;
    if (!seen.has(key)) {
      seen.add(key);
      ordered.push(key);
    }
  }
  if (allowsUnknownColumns(board)) {
    for (const rec of records) {
      const key = columnKeyFromValue(
        getNestedValue(rec.data, board.column_field),
      );
      if (!seen.has(key)) {
        seen.add(key);
        ordered.push(key);
      }
    }
  } else {
    const hasEmpty = records.some(
      (rec) =>
        !seen.has(
          columnKeyFromValue(getNestedValue(rec.data, board.column_field)),
        ),
    );
    if (hasEmpty && !seen.has(EMPTY_COLUMN_SENTINEL)) {
      ordered.push(EMPTY_COLUMN_SENTINEL);
    }
  }
  return ordered;
}

export function formatGroupLabel(groups: Record<string, unknown>): string {
  const entries = Object.entries(groups);
  if (entries.length === 0) return "All records";
  return entries
    .map(
      ([k, v]) =>
        `${k}: ${v === null || v === undefined ? "null" : formatCellValue(v)}`,
    )
    .join(" · ");
}
