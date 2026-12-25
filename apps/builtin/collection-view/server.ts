/**
 * Built-in Collection View App Server (#1658).
 *
 * Implements the web-standard `export default { fetch(request) }` contract.
 * Placement configuration is always read live from the App API
 * (`placementSettings` on `POST /api/app`), never from query parameters or
 * browser bridge messages (#1658 decision 37).
 *
 * Expected App API `placementSettings` GraphQL contract:
 *   query PlacementSettings {
 *     placementSettings {
 *       placementId
 *       node
 *       name
 *       settings
 *     }
 *   }
 */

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

interface PlacementEnvelope {
  placementId?: string;
  node: string;
  name?: string;
  settings: PlacementConfig;
}

interface RecordItem {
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

interface RecordPage {
  records: RecordItem[];
  total: number;
  limit: number;
  offset: number;
}

interface AggregateRow {
  groups: Record<string, unknown>;
  totalCount: number;
  values: Record<string, unknown>;
  skipped: Record<string, number>;
}

interface GraphQLErrorItem {
  message: string;
  extensions?: {
    code?: string;
    details?: unknown;
  };
}

interface GraphQLPayload<T> {
  data?: T;
  errors?: GraphQLErrorItem[];
}

class AppApiError extends Error {
  readonly code: string;
  readonly status: number;
  readonly details?: unknown;

  constructor(
    message: string,
    code: string,
    status: number,
    details?: unknown,
  ) {
    super(message);
    this.code = code;
    this.status = status;
    this.details = details;
  }
}

export interface HandlerOptions {
  apiUrl?: string;
  fetch?: typeof globalThis.fetch;
}

const DEFAULT_API_URL = "http://api.aidash.internal/";
const DEFAULT_PAGE_SIZE = 25;
const EMPTY_COLUMN_SENTINEL = "__empty__";
const VIEWER_TOKEN_HEADER = "x-aidash-viewer-token";
const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const FORBIDDEN_PATH_SEGMENTS = new Set([
  "__proto__",
  "constructor",
  "prototype",
]);

const PLACEMENT_SETTINGS_QUERY = `
  query PlacementSettings {
    placementSettings {
      placementId
      node
      name
      settings
    }
  }
`;

const RECORDS_QUERY = `
  query CollectionRecords(
    $node: String!
    $collectionName: String
    $filter: JSON
    $sort: [SortSpecInput!]
    $limit: Int
    $offset: Int
  ) {
    records(
      node: $node
      collectionName: $collectionName
      filter: $filter
      sort: $sort
      limit: $limit
      offset: $offset
    ) {
      records {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
        deletedAt
      }
      total
      limit
      offset
    }
  }
`;

const RECORD_QUERY = `
  query CollectionRecord($node: String!, $collectionName: String, $id: ID!) {
    record(node: $node, collectionName: $collectionName, id: $id) {
      id
      collectionId
      version
      data
      createdBy
      createdAt
      updatedBy
      updatedAt
      deletedAt
    }
  }
`;

const INSERT_RECORD_MUTATION = `
  mutation InsertRecord($node: String!, $collectionName: String, $data: JSON!) {
    insertRecord(node: $node, collectionName: $collectionName, data: $data) {
      record {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
      version
      changedFields
    }
  }
`;

const UPDATE_RECORD_MUTATION = `
  mutation UpdateRecord(
    $node: String!
    $collectionName: String
    $id: ID!
    $expectedVersion: Int!
    $patch: JSON!
  ) {
    updateRecord(
      node: $node
      collectionName: $collectionName
      id: $id
      expectedVersion: $expectedVersion
      patch: $patch
    ) {
      record {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
      version
      changedFields
    }
  }
`;

const AGGREGATE_RECORDS_QUERY = `
  query AggregateRecords(
    $node: String!
    $collectionName: String
    $filter: JSON
    $groupBy: [GroupBySpecInput!]
    $aggregates: [AggregateSpecInput!]!
  ) {
    aggregateRecords(
      node: $node
      collectionName: $collectionName
      filter: $filter
      groupBy: $groupBy
      aggregates: $aggregates
    ) {
      groups
      totalCount
      values
      skipped
    }
  }
`;

function resolveDefaultApiUrl(): string {
  try {
    const env = Deno.env.get("AIDASH_API_URL");
    if (env && env.trim().length > 0) {
      return env.endsWith("/") ? env : `${env}/`;
    }
  } catch {
    // Hardened App Pod launches Deno without --allow-env; fall back to fixed host.
  }
  return DEFAULT_API_URL;
}

function normalizeBaseUrl(raw: string): string {
  return raw.endsWith("/") ? raw : `${raw}/`;
}

export function escapeHtml(value: unknown): string {
  const str = value === null || value === undefined ? "" : String(value);
  return str
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function htmlResponse(
  body: string,
  status = 200,
  extraHeaders?: Record<string, string>,
): Response {
  const headers = new Headers({
    "content-type": "text/html; charset=utf-8",
    "cache-control": "private, no-store",
    "x-content-type-options": "nosniff",
  });
  if (extraHeaders) {
    for (const [k, v] of Object.entries(extraHeaders)) {
      if (k.toLowerCase() === VIEWER_TOKEN_HEADER) continue;
      headers.set(k, v);
    }
  }
  return new Response(body, { status, headers });
}

function statusForErrorCode(code: string): number {
  switch (code) {
    case "UNAUTHORIZED":
      return 401;
    case "FORBIDDEN":
      return 403;
    case "REFUSED":
    case "BUDGET_EXHAUSTED":
      return 402;
    case "NOT_FOUND":
      return 404;
    case "CONFLICT":
    case "VERSION_CONFLICT":
      return 409;
    case "INVALID":
    case "UNPROCESSABLE":
    case "RULE_VIOLATION":
    case "DUPLICATE_KEY":
    case "BROKEN_REFERENCE":
    case "QUOTA_EXCEEDED":
      return 422;
    case "UNAVAILABLE":
      return 503;
    case "INTERNAL":
    default:
      return 502;
  }
}

function sanitizeMessage(message: string, viewerToken: string): string {
  if (!viewerToken) return message;
  return message.replaceAll(viewerToken, "[redacted]");
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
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

function toPlainJsonObject(
  value: Record<string, unknown>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(value)) {
    if (FORBIDDEN_PATH_SEGMENTS.has(k)) continue;
    out[k] = isPlainObject(v) ? toPlainJsonObject(v) : v;
  }
  return out;
}

function formatCellValue(value: unknown): string {
  if (value === undefined || value === null) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") {
    return String(value);
  }
  return JSON.stringify(value);
}

function formatInputValue(value: unknown): string {
  if (value === undefined || value === null) return "";
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") {
    return String(value);
  }
  return JSON.stringify(value);
}

/** The type a value already has, for a field whose settings name none. */
function inferValueType(value: unknown): ValueType | undefined {
  if (typeof value === "boolean") return "boolean";
  if (typeof value === "number") return "number";
  return undefined;
}

/** Forms submit line breaks as CRLF. */
function withoutCarriageReturns(text: string): string {
  return text.replace(/\r\n?/g, "\n");
}

function formatErrorDetails(details: unknown): string {
  if (details === undefined || details === null) return "";
  if (typeof details === "string") return details;
  return JSON.stringify(details);
}

function normalizeFields(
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

function toGqlValueType(valueType: ValueType): string {
  return valueType.toUpperCase();
}

function toGqlSort(
  sort: SortSpec[] | undefined,
): Array<Record<string, string>> | undefined {
  if (!sort || sort.length === 0) return undefined;
  return sort.map((s) => ({
    field: s.field,
    valueType: toGqlValueType(s.value_type),
    direction: s.direction.toUpperCase(),
  }));
}

function toGqlGroupBy(
  groupBy: GroupBySpec[] | undefined,
): Array<Record<string, string>> | undefined {
  if (!groupBy || groupBy.length === 0) return undefined;
  return groupBy.map((g) => ({
    field: g.field,
    valueType: toGqlValueType(g.value_type),
  }));
}

function toGqlAggregates(
  aggregates: AggregateSpec[],
): Array<Record<string, string>> {
  return aggregates.map((agg) => {
    const out: Record<string, string> = {
      name: agg.name,
      op: agg.op.toUpperCase(),
    };
    if (agg.field) out.field = agg.field;
    if (agg.value_type) out.valueType = toGqlValueType(agg.value_type);
    return out;
  });
}

// What a Collection's datetime rule accepts.
const RFC3339_RE =
  /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})$/i;
/** A date picker shows nothing for any other value, and would clear it. */
const DATE_PICKER_RE =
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

function parseNonNegativeInt(raw: string | null, fallback = 0): number {
  if (raw === null || raw.trim() === "") return fallback;
  if (!/^\d+$/.test(raw.trim())) return fallback;
  const parsed = Number(raw.trim());
  return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : fallback;
}

function parseExpectedVersion(raw: unknown): number {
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

function columnKeyFromValue(value: unknown): string {
  if (value === undefined || value === null || value === "") {
    return EMPTY_COLUMN_SENTINEL;
  }
  return formatCellValue(value);
}

function columnLabelFromKey(key: string): string {
  return key === EMPTY_COLUMN_SENTINEL ? "Unassigned" : key;
}

function renderAlertBanner(
  message: string,
  details = "",
  variant: "error" | "success" = "error",
): string {
  const cls = variant === "success" ? "cv-alert cv-alert-success" : "cv-alert";
  const detailHtml = details
    ? `<span class="cv-hint cv-mono">${escapeHtml(details)}</span>`
    : "";
  return `
    <div class="${cls}" role="${variant === "success" ? "status" : "alert"}">
      <div>
        <strong>${escapeHtml(message)}</strong>
        ${detailHtml}
      </div>
    </div>
  `;
}

function renderConflictBanner(message: string): string {
  return `
    <div class="cv-alert cv-conflict-banner" role="alert" data-conflict="true">
      <div>
        <strong>Version conflict</strong>
        <p class="cv-subtitle">${escapeHtml(message)} Reload to fetch the latest version before retrying.</p>
      </div>
      <button
        type="button"
        class="cv-btn cv-btn-primary cv-btn-sm"
        hx-get="/view"
        hx-target="#app-content"
        hx-swap="innerHTML"
      >
        Refresh
      </button>
    </div>
  `;
}

function renderViewHeader(
  placement: PlacementEnvelope,
  badgeText: string,
  rightText?: string,
): string {
  const heading =
    placement.settings.title || placement.name || placement.settings.collection;
  const rightHtml = rightText
    ? `<span class="cv-subtitle tabular">${escapeHtml(rightText)}</span>`
    : "";
  return `
    <header class="cv-header">
      <div class="cv-header-meta">
        <h1 class="cv-title">${escapeHtml(heading)}</h1>
        <span class="cv-badge cv-badge-brand">${escapeHtml(badgeText)}</span>
        <span class="cv-badge cv-mono">${escapeHtml(placement.settings.collection)}</span>
      </div>
      <div class="cv-header-meta">
        ${rightHtml}
        <button
          type="button"
          class="cv-btn cv-btn-sm"
          hx-get="/view"
          hx-target="#app-content"
          hx-swap="innerHTML"
        >
          Refresh
        </button>
      </div>
    </header>
  `;
}

function renderPager(page: RecordPage): string {
  const start = page.records.length === 0 ? 0 : page.offset + 1;
  const end = Math.min(page.offset + page.records.length, page.total);
  const turn = (offset: number, label: string) =>
    `<button type="button" class="cv-btn cv-btn-sm" hx-get="/view?offset=${offset}" hx-target="#app-content" hx-swap="innerHTML">${label}</button>`;
  const nextOffset = page.offset + page.limit;
  return `
    <footer class="cv-pager">
      <span class="tabular">Showing ${start}-${end} of ${page.total}</span>
      <div class="cv-pager-actions">
        ${page.offset > 0 ? turn(Math.max(0, page.offset - page.limit), "Previous") : ""}
        ${nextOffset < page.total ? turn(nextOffset, "Next") : ""}
      </div>
    </footer>
  `;
}

function renderTableView(
  placement: PlacementEnvelope,
  page: RecordPage,
): string {
  const fields = normalizeFields(placement.settings.fields, page.records);
  const headerCells = fields
    .map((f) => `<th scope="col">${escapeHtml(f.label || f.field)}</th>`)
    .join("");

  const bodyRows = page.records
    .map((record) => {
      const cells = fields
        .map((f) => {
          const val = formatCellValue(getNestedValue(record.data, f.field));
          return `<td>${escapeHtml(val)}</td>`;
        })
        .join("");
      const safeId = escapeHtml(record.id);
      const urlId = encodeURIComponent(record.id);
      return `
        <tr data-record-id="${safeId}" data-version="${record.version}">
          ${cells}
          <td class="cv-mono tabular">v${record.version}</td>
          <td>
            <button
              type="button"
              class="cv-btn cv-btn-sm"
              hx-get="/records/${escapeHtml(urlId)}"
              hx-target="#drawer-slot"
              hx-swap="innerHTML"
            >
              Details
            </button>
          </td>
        </tr>
      `;
    })
    .join("");

  const content =
    page.records.length === 0
      ? `<div class="cv-empty">No records match this view.</div>`
      : `
      <div class="cv-table-wrap">
        <table class="cv-table">
          <thead>
            <tr>
              ${headerCells}
              <th scope="col">Version</th>
              <th scope="col">Actions</th>
            </tr>
          </thead>
          <tbody>${bodyRows}</tbody>
        </table>
      </div>
    `;

  return `
    <section class="cv-root" data-view="table" data-offset="${page.offset}" data-collection="${escapeHtml(placement.settings.collection)}">
      ${renderViewHeader(placement, "Table", `${page.total} records`)}
      <div class="cv-surface">
        ${content}
        ${renderPager(page)}
      </div>
    </section>
  `;
}

/** Whether the board shows and accepts columns its settings do not list. */
function allowsUnknownColumns(board: BoardSettings): boolean {
  const configured = board.columns ?? [];
  return configured.length === 0 || board.allow_unknown_column === true;
}

function deriveBoardColumns(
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

function renderBoardView(
  placement: PlacementEnvelope,
  page: RecordPage,
  bannerHtml = "",
): string {
  const board = placement.settings.board;
  if (!board) {
    return renderAlertBanner("Board view requires 'board' settings.");
  }
  const columns = deriveBoardColumns(board, page.records);
  const grouped = new Map<string, RecordItem[]>();
  for (const col of columns) grouped.set(col, []);

  for (const rec of page.records) {
    const rawKey = columnKeyFromValue(
      getNestedValue(rec.data, board.column_field),
    );
    const bucketKey = grouped.has(rawKey)
      ? rawKey
      : grouped.has(EMPTY_COLUMN_SENTINEL)
        ? EMPTY_COLUMN_SENTINEL
        : (columns[0] ?? EMPTY_COLUMN_SENTINEL);
    const list = grouped.get(bucketKey) ?? [];
    list.push(rec);
    grouped.set(bucketKey, list);
  }

  const titleField = board.title_field;
  const subtitleField = board.subtitle_field;

  const columnHtml = columns
    .map((colKey) => {
      const items = grouped.get(colKey) ?? [];
      const cards = items
        .map((rec) => {
          const titleVal = titleField
            ? formatCellValue(getNestedValue(rec.data, titleField))
            : formatCellValue(
                getNestedValue(rec.data, "title") ??
                  getNestedValue(rec.data, "name") ??
                  rec.id.slice(0, 8),
              );
          const subtitleVal = subtitleField
            ? formatCellValue(getNestedValue(rec.data, subtitleField))
            : "";
          const urlId = encodeURIComponent(rec.id);
          const options = columns
            .map((opt) => {
              const selected = opt === colKey ? " selected" : "";
              return `<option value="${escapeHtml(opt)}"${selected}>${escapeHtml(columnLabelFromKey(opt))}</option>`;
            })
            .join("");

          return `
            <article
              class="cv-card"
              draggable="true"
              data-board-card="${escapeHtml(rec.id)}"
              data-version="${rec.version}"
            >
              <div class="cv-card-title">${escapeHtml(titleVal || rec.id.slice(0, 8))}</div>
              ${subtitleVal ? `<div class="cv-card-subtitle">${escapeHtml(subtitleVal)}</div>` : ""}
              <div class="cv-card-footer">
                <button
                  type="button"
                  class="cv-btn cv-btn-ghost cv-btn-sm"
                  hx-get="/records/${escapeHtml(urlId)}"
                  hx-target="#drawer-slot"
                  hx-swap="innerHTML"
                >
                  Edit · v${rec.version}
                </button>
                <form
                  class="cv-move-form"
                  data-move-form
                  hx-post="/records/${escapeHtml(urlId)}/move?offset=${page.offset}"
                  hx-target="#app-content"
                  hx-swap="innerHTML"
                >
                  <input type="hidden" name="expected_version" value="${rec.version}" />
                  <select class="cv-select" name="column" aria-label="Move card to column">
                    ${options}
                  </select>
                  <button type="submit" class="cv-btn cv-btn-sm">Move</button>
                </form>
              </div>
            </article>
          `;
        })
        .join("");

      return `
        <section class="cv-column" data-board-column="${escapeHtml(colKey)}">
          <div class="cv-column-header">
            <h2 class="cv-column-title">${escapeHtml(columnLabelFromKey(colKey))}</h2>
            <span class="cv-badge tabular">${items.length}</span>
          </div>
          ${cards || `<p class="cv-hint">Drop cards here</p>`}
        </section>
      `;
    })
    .join("");

  return `
    <section class="cv-root" data-view="board" data-offset="${page.offset}" data-collection="${escapeHtml(placement.settings.collection)}">
      ${renderViewHeader(placement, "Board", `${page.total} records`)}
      ${bannerHtml}
      <div class="cv-board">
        ${columnHtml || `<div class="cv-empty">No columns configured yet.</div>`}
      </div>
      ${page.total > page.records.length ? renderPager(page) : ""}
    </section>
  `;
}

function renderFormField(field: FormFieldConfig): string {
  const name = `f:${field.field}`;
  const label = field.label || field.field;
  const requiredAttr = field.required ? " required" : "";
  const placeholderAttr = field.placeholder
    ? ` placeholder="${escapeHtml(field.placeholder)}"`
    : "";
  const defaultStr = formatInputValue(field.default_value);
  const configuredType =
    field.input_type ||
    (field.value_type === "boolean"
      ? "checkbox"
      : field.value_type === "integer" || field.value_type === "number"
        ? "number"
        : field.value_type === "datetime"
          ? "datetime-local"
          : "text");
  const inputType =
    configuredType === "datetime-local" && !DATE_PICKER_RE.test(defaultStr)
      ? "text"
      : configuredType;
  const requiredMark = field.required
    ? ` <span aria-hidden="true">*</span>`
    : "";

  if (inputType === "checkbox") {
    const checked = field.default_value === true ? " checked" : "";
    return `
      <div class="cv-field">
        <input type="hidden" name="f_present:${escapeHtml(field.field)}" value="1" />
        <label class="cv-checkbox-row">
          <input type="checkbox" name="${escapeHtml(name)}" value="true"${checked} />
          <span class="cv-label">${escapeHtml(label)}${requiredMark}</span>
        </label>
      </div>
    `;
  }
  if (inputType === "textarea") {
    return `
      <div class="cv-field">
        <label class="cv-label">${escapeHtml(label)}${requiredMark}</label>
        <input type="hidden" name="f_present:${escapeHtml(field.field)}" value="1" />
        <textarea class="cv-textarea" name="${escapeHtml(name)}"${requiredAttr}${placeholderAttr}>${escapeHtml(defaultStr)}</textarea>
      </div>
    `;
  }
  if (inputType === "select") {
    const opts = (field.options ?? [])
      .map((opt) => {
        const selected = opt === defaultStr ? " selected" : "";
        return `<option value="${escapeHtml(opt)}"${selected}>${escapeHtml(opt)}</option>`;
      })
      .join("");
    return `
      <div class="cv-field">
        <label class="cv-label">${escapeHtml(label)}${requiredMark}</label>
        <input type="hidden" name="f_present:${escapeHtml(field.field)}" value="1" />
        <select class="cv-select" name="${escapeHtml(name)}"${requiredAttr}>
          <option value="">Select...</option>
          ${opts}
        </select>
      </div>
    `;
  }
  const stepAttr =
    inputType === "number"
      ? field.value_type === "integer"
        ? ` step="1"`
        : ` step="any"`
      : "";
  return `
    <div class="cv-field">
      <label class="cv-label">${escapeHtml(label)}${requiredMark}</label>
      <input type="hidden" name="f_present:${escapeHtml(field.field)}" value="1" />
      <input
        class="cv-input"
        type="${escapeHtml(inputType)}"
        name="${escapeHtml(name)}"
        value="${escapeHtml(defaultStr)}"${stepAttr}${requiredAttr}${placeholderAttr}
      />
    </div>
  `;
}

function renderFormView(placement: PlacementEnvelope, bannerHtml = ""): string {
  const form = placement.settings.form;
  if (!form || form.fields.length === 0) {
    return renderAlertBanner("Form view requires 'form.fields' settings.");
  }
  const submitLabel = form.submit_label || "Create record";
  const fieldsHtml = form.fields.map(renderFormField).join("");
  const heading = form.title
    ? `<h2 class="cv-title">${escapeHtml(form.title)}</h2>`
    : "";

  return `
    <section class="cv-root" data-view="form" data-collection="${escapeHtml(placement.settings.collection)}">
      ${renderViewHeader(placement, "Form")}
      ${bannerHtml}
      <div class="cv-surface">
        <form
          class="cv-form"
          hx-post="/records"
          hx-target="#app-content"
          hx-swap="innerHTML"
        >
          ${heading}
          ${fieldsHtml}
          <div class="cv-form-actions">
            <button type="submit" class="cv-btn cv-btn-primary">${escapeHtml(submitLabel)}</button>
          </div>
        </form>
      </div>
    </section>
  `;
}

function formatGroupLabel(groups: Record<string, unknown>): string {
  const entries = Object.entries(groups);
  if (entries.length === 0) return "All records";
  return entries
    .map(
      ([k, v]) =>
        `${k}: ${v === null || v === undefined ? "null" : formatCellValue(v)}`,
    )
    .join(" · ");
}

function renderSkippedBadge(
  skippedCount: number,
  includeZero: boolean,
): string {
  if (!Number.isFinite(skippedCount)) return "";
  if (skippedCount <= 0 && !includeZero) return "";
  const cls =
    skippedCount > 0 ? "cv-skipped-badge tabular" : "cv-badge tabular";
  return `<span class="${cls}" data-skipped="${skippedCount}">${skippedCount} skipped</span>`;
}

function renderAggregateView(
  placement: PlacementEnvelope,
  rows: AggregateRow[],
): string {
  const agg = placement.settings.aggregate;
  if (!agg || agg.aggregates.length === 0) {
    return renderAlertBanner(
      "Aggregate view requires 'aggregate.aggregates' settings.",
    );
  }
  const display = agg.display || "numbers";
  const includeZero = agg.include_zero_skipped === true;

  if (rows.length === 0) {
    return `
      <section class="cv-root" data-view="aggregate" data-collection="${escapeHtml(placement.settings.collection)}">
        ${renderViewHeader(placement, "Aggregate", "0 groups")}
        <div class="cv-surface"><div class="cv-empty">No matching records to aggregate.</div></div>
      </section>
    `;
  }

  let bodyHtml = "";
  if (display === "bars") {
    const sections = agg.aggregates
      .map((spec) => {
        const numericValues = rows.map((row) => {
          const val = row.values[spec.name];
          return typeof val === "number" && Number.isFinite(val) ? val : 0;
        });
        const maxVal = Math.max(...numericValues.map((n) => Math.abs(n)), 0);
        const bars = rows
          .map((row, idx) => {
            const label = formatGroupLabel(row.groups);
            const rawVal = row.values[spec.name];
            const num = numericValues[idx];
            const pct =
              maxVal > 0
                ? Math.max(0, Math.min(100, (Math.abs(num) / maxVal) * 100))
                : 0;
            const skipped = Number(row.skipped[spec.name] ?? 0);
            const valText =
              rawVal === null || rawVal === undefined ? "—" : String(rawVal);
            return `
              <div class="cv-bar-row">
                <span class="cv-mono">${escapeHtml(label)}</span>
                <div class="cv-bar-track" role="img" aria-label="${escapeHtml(`${label}: ${valText}`)}">
                  <div class="cv-bar-fill" style="width: ${pct.toFixed(1)}%"></div>
                </div>
                <div class="cv-bar-value tabular">
                  <span>${escapeHtml(valText)}</span>
                  ${renderSkippedBadge(skipped, includeZero)}
                </div>
              </div>
            `;
          })
          .join("");
        return `
          <article class="cv-agg-card">
            <div class="cv-agg-card-header">
              <h2 class="cv-title">${escapeHtml(spec.name)}</h2>
              <span class="cv-badge">${escapeHtml(spec.op)}</span>
            </div>
            <div class="cv-bars">${bars}</div>
          </article>
        `;
      })
      .join("");
    bodyHtml = `<div class="cv-agg-grid">${sections}</div>`;
  } else {
    const cards = rows
      .map((row) => {
        const label = formatGroupLabel(row.groups);
        const metrics = agg.aggregates
          .map((spec) => {
            const rawVal = row.values[spec.name];
            const valText =
              rawVal === null || rawVal === undefined ? "—" : String(rawVal);
            const skipped = Number(row.skipped[spec.name] ?? 0);
            return `
              <div class="cv-metric">
                <span class="cv-metric-label">${escapeHtml(spec.name)} (${escapeHtml(spec.op)})</span>
                <span class="cv-metric-value tabular">${escapeHtml(valText)}</span>
                ${renderSkippedBadge(skipped, includeZero)}
              </div>
            `;
          })
          .join("");
        return `
          <article class="cv-agg-card">
            <div class="cv-agg-card-header">
              <h2 class="cv-title cv-mono">${escapeHtml(label)}</h2>
              <span class="cv-badge tabular">${row.totalCount} rows</span>
            </div>
            <div class="cv-agg-metrics">${metrics}</div>
          </article>
        `;
      })
      .join("");
    bodyHtml = `<div class="cv-agg-grid">${cards}</div>`;
  }

  return `
    <section class="cv-root" data-view="aggregate" data-collection="${escapeHtml(placement.settings.collection)}">
      ${renderViewHeader(placement, "Aggregate", `${rows.length} groups`)}
      ${bodyHtml}
    </section>
  `;
}

function renderRecordDrawer(
  placement: PlacementEnvelope,
  record: RecordItem,
  bannerHtml = "",
): string {
  const fields = normalizeFields(placement.settings.fields, [record]);
  const urlId = encodeURIComponent(record.id);
  const editInputs = fields
    .map((f) => {
      const value = getNestedValue(record.data, f.field);
      const label = f.label || f.field;
      if (isPlainObject(value) || Array.isArray(value)) {
        return `
          <div class="cv-field">
            <label class="cv-label">${escapeHtml(label)}</label>
            <pre class="cv-json-preview">${escapeHtml(JSON.stringify(value, null, 2))}</pre>
            <span class="cv-hint">Edit structured values with Merge Patch JSON below.</span>
          </div>
        `;
      }
      const valueType = f.value_type ?? inferValueType(value);
      const name = escapeHtml(f.field);
      const shown =
        valueType === "boolean"
          ? value === true
            ? "true"
            : ""
          : formatInputValue(value);
      // The save leaves out what was not edited, so it needs what was shown.
      const markers = `
            <input type="hidden" name="f_present:${name}" value="1" />
            <input type="hidden" name="o:${name}" value="${escapeHtml(shown)}" />
            ${valueType ? `<input type="hidden" name="t:${name}" value="${valueType}" />` : ""}`;
      if (valueType === "boolean") {
        return `
          <div class="cv-field">${markers}
            <label class="cv-checkbox-row">
              <input type="checkbox" name="f:${name}" value="true"${shown ? " checked" : ""} />
              <span class="cv-label">${escapeHtml(label)}</span>
            </label>
          </div>
        `;
      }
      if (shown.includes("\n")) {
        return `
          <div class="cv-field">
            <label class="cv-label">${escapeHtml(label)}</label>${markers}
            <textarea class="cv-textarea" name="f:${name}">\n${escapeHtml(shown)}</textarea>
          </div>
        `;
      }
      const inputType =
        valueType === "integer" || valueType === "number"
          ? "number"
          : valueType === "datetime" && DATE_PICKER_RE.test(shown)
            ? "datetime-local"
            : "text";
      // An inferred whole number may become a fraction.
      const stepAttr =
        inputType === "number"
          ? f.value_type === "integer"
            ? ` step="1"`
            : ` step="any"`
          : "";
      return `
        <div class="cv-field">
          <label class="cv-label">${escapeHtml(label)}</label>${markers}
          <input
            class="cv-input"
            type="${inputType}"
            name="f:${name}"
            value="${escapeHtml(shown)}"${stepAttr}
          />
        </div>
      `;
    })
    .join("");

  return `
    <div class="cv-drawer-backdrop" role="dialog" aria-modal="true" aria-label="Record details">
      <aside class="cv-drawer">
        <header class="cv-drawer-header">
          <div>
            <h2 class="cv-title cv-mono">${escapeHtml(record.id)}</h2>
            <span class="cv-badge cv-badge-brand tabular">v${record.version}</span>
          </div>
          <button type="button" class="cv-btn cv-btn-sm" data-drawer-close>Close</button>
        </header>
        ${bannerHtml}
        <dl class="cv-meta-grid">
          <div>
            <dt class="cv-meta-label">Created by</dt>
            <dd>${escapeHtml(record.createdBy)}</dd>
          </div>
          <div>
            <dt class="cv-meta-label">Updated by</dt>
            <dd>${escapeHtml(record.updatedBy)}</dd>
          </div>
          <div>
            <dt class="cv-meta-label">Updated at</dt>
            <dd class="tabular">${escapeHtml(record.updatedAt)}</dd>
          </div>
        </dl>
        <form
          class="cv-form"
          hx-post="/records/${escapeHtml(urlId)}"
          hx-target="#drawer-slot"
          hx-swap="innerHTML"
        >
          <input type="hidden" name="expected_version" value="${record.version}" />
          ${editInputs}
          <div class="cv-field">
            <label class="cv-label">Merge Patch JSON (optional, RFC 7396)</label>
            <textarea
              class="cv-textarea cv-mono"
              name="patch_json"
              placeholder='{"nested": {"field": "value"}}'
            ></textarea>
            <span class="cv-hint">Fields not listed are preserved untouched.</span>
          </div>
          <div class="cv-form-actions">
            <button type="submit" class="cv-btn cv-btn-primary">Save changes</button>
            <button type="button" class="cv-btn" data-drawer-close>Cancel</button>
          </div>
        </form>
        <details>
          <summary class="cv-hint">Raw Record JSON</summary>
          <pre class="cv-json-preview">${escapeHtml(JSON.stringify(record.data, null, 2))}</pre>
        </details>
      </aside>
    </div>
  `;
}

async function parseSubmission(
  request: Request,
): Promise<{ json?: Record<string, unknown>; form?: FormData }> {
  const ct = (request.headers.get("content-type") || "").toLowerCase();
  if (ct.includes("application/json")) {
    let parsed: unknown;
    try {
      parsed = await request.json();
    } catch {
      throw new AppApiError("Invalid JSON request body.", "INVALID", 400);
    }
    if (!isPlainObject(parsed)) {
      throw new AppApiError(
        "JSON request body must be an object.",
        "INVALID",
        400,
      );
    }
    return { json: parsed };
  }
  try {
    return { form: await request.formData() };
  } catch {
    throw new AppApiError("Unable to parse form body.", "INVALID", 400);
  }
}

function buildFieldTypeLookup(
  placement: PlacementEnvelope,
): Map<string, ValueType> {
  const map = new Map<string, ValueType>();
  for (const entry of placement.settings.fields ?? []) {
    if (typeof entry !== "string" && entry.value_type) {
      map.set(entry.field, entry.value_type);
    }
  }
  for (const entry of placement.settings.form?.fields ?? []) {
    if (entry.value_type) {
      map.set(entry.field, entry.value_type);
    }
  }
  return map;
}

function extractPatchFromSubmission(
  placement: PlacementEnvelope,
  submission: { json?: Record<string, unknown>; form?: FormData },
): { expectedVersion: number; patch: Record<string, unknown> } {
  if (submission.json) {
    const expectedVersion = parseExpectedVersion(
      submission.json.expected_version,
    );
    const rawPatch = submission.json.patch;
    if (!isPlainObject(rawPatch)) {
      throw new AppApiError("JSON 'patch' must be an object.", "INVALID", 400);
    }
    return { expectedVersion, patch: toPlainJsonObject(rawPatch) };
  }

  const form = submission.form!;
  const expectedVersion = parseExpectedVersion(form.get("expected_version"));
  const typeMap = buildFieldTypeLookup(placement);
  let patch: Record<string, unknown> = {};

  const rawPatchJson = form.get("patch_json");
  if (typeof rawPatchJson === "string" && rawPatchJson.trim().length > 0) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(rawPatchJson);
    } catch {
      throw new AppApiError("Invalid Merge Patch JSON.", "INVALID", 400);
    }
    if (!isPlainObject(parsed)) {
      throw new AppApiError(
        "Merge Patch JSON must be an object.",
        "INVALID",
        400,
      );
    }
    patch = toPlainJsonObject(parsed);
  }

  const presentFields = new Set<string>();
  for (const key of form.keys()) {
    if (key.startsWith("f_present:")) {
      presentFields.add(key.slice("f_present:".length));
    }
  }

  for (const fieldPath of presentFields) {
    const entered = form.get(`f:${fieldPath}`);
    const shown = form.get(`o:${fieldPath}`);
    const raw =
      typeof entered === "string" ? withoutCarriageReturns(entered) : null;
    if (
      typeof shown === "string" &&
      (raw ?? "") === withoutCarriageReturns(shown)
    ) {
      continue;
    }
    const inferred = form.get(`t:${fieldPath}`);
    const valueType =
      typeMap.get(fieldPath) ??
      (inferred === "boolean" || inferred === "number" ? inferred : undefined);
    if (valueType === "boolean") {
      setMergePatchPath(patch, fieldPath, raw !== null);
    } else if (raw !== null) {
      setMergePatchPath(
        patch,
        fieldPath,
        coerceFieldValue(raw, valueType, true),
      );
    }
  }

  for (const [key, val] of form.entries()) {
    if (!key.startsWith("f:")) continue;
    const fieldPath = key.slice("f:".length);
    if (presentFields.has(fieldPath) || typeof val !== "string") continue;
    const valueType = typeMap.get(fieldPath);
    setMergePatchPath(patch, fieldPath, coerceFieldValue(val, valueType, true));
  }

  return { expectedVersion, patch: toPlainJsonObject(patch) };
}

function extractInsertDataFromSubmission(
  placement: PlacementEnvelope,
  submission: { json?: Record<string, unknown>; form?: FormData },
): Record<string, unknown> {
  if (submission.json) {
    const candidate = isPlainObject(submission.json.data)
      ? submission.json.data
      : submission.json;
    return toPlainJsonObject(candidate);
  }
  const form = submission.form!;
  const data: Record<string, unknown> = {};
  const formFields = placement.settings.form?.fields ?? [];
  const configuredMap = new Map(formFields.map((f) => [f.field, f]));

  if (formFields.length > 0) {
    for (const f of formFields) {
      const raw = form.get(`f:${f.field}`);
      if (f.value_type === "boolean" || f.input_type === "checkbox") {
        const checked = raw !== null;
        if (f.required && !checked) {
          throw new AppApiError(
            `Field '${f.label || f.field}' is required.`,
            "INVALID",
            400,
          );
        }
        setMergePatchPath(data, f.field, checked);
      } else {
        const str = typeof raw === "string" ? raw : "";
        if (f.required && str.trim() === "") {
          throw new AppApiError(
            `Field '${f.label || f.field}' is required.`,
            "INVALID",
            400,
          );
        }
        if (str !== "") {
          setMergePatchPath(
            data,
            f.field,
            coerceFieldValue(str, f.value_type, false),
          );
        }
      }
    }
  } else {
    for (const [key, val] of form.entries()) {
      if (!key.startsWith("f:") || typeof val !== "string" || val === "") {
        continue;
      }
      const fieldPath = key.slice("f:".length);
      const spec = configuredMap.get(fieldPath);
      setMergePatchPath(
        data,
        fieldPath,
        coerceFieldValue(val, spec?.value_type, false),
      );
    }
  }
  return toPlainJsonObject(data);
}

/** Whether the browser opens a page here, not htmx a part of one. */
function isDocumentRequest(request: Request, pathname: string): boolean {
  if (pathname === "/") return true;
  return (
    pathname === "/view" &&
    request.headers.get("hx-request") === null &&
    (request.headers.get("accept") ?? "").includes("text/html")
  );
}

/** `static/index.html`, whose view starts on the page the URL names. */
async function documentShell(url: URL): Promise<string> {
  const shell = await Deno.readTextFile(
    new URL("./static/index.html", import.meta.url),
  );
  const offset = parseNonNegativeInt(url.searchParams.get("offset"), 0);
  return offset > 0
    ? shell.replace('data-offset="0"', `data-offset="${offset}"`)
    : shell;
}

export function createHandler(
  options: HandlerOptions = {},
): (request: Request) => Promise<Response> {
  const apiBase = normalizeBaseUrl(options.apiUrl ?? resolveDefaultApiUrl());
  const doFetch = options.fetch ?? globalThis.fetch;

  async function graphql<T>(
    viewerToken: string,
    query: string,
    variables: Record<string, unknown> = {},
  ): Promise<T> {
    let response: Response;
    try {
      response = await doFetch(`${apiBase}api/app`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          // boundary.rs authenticates POST /api/app only via Authorization: Bearer.
          authorization: `Bearer ${viewerToken}`,
        },
        body: JSON.stringify({ query, variables }),
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      throw new AppApiError(
        `App API unreachable: ${sanitizeMessage(msg, viewerToken)}`,
        "UPSTREAM",
        502,
      );
    }

    if (!response.ok) {
      const status =
        response.status === 401 || response.status === 403
          ? response.status
          : 502;
      throw new AppApiError(
        `App API returned HTTP ${response.status}.`,
        status === 401
          ? "UNAUTHORIZED"
          : status === 403
            ? "FORBIDDEN"
            : "UPSTREAM",
        status,
      );
    }

    let payload: GraphQLPayload<T>;
    try {
      payload = (await response.json()) as GraphQLPayload<T>;
    } catch {
      throw new AppApiError(
        "Invalid JSON response from App API.",
        "UPSTREAM",
        502,
      );
    }

    if (payload.errors && payload.errors.length > 0) {
      const first = payload.errors[0];
      const code = first.extensions?.code || "INTERNAL";
      const message = sanitizeMessage(
        payload.errors.map((e) => e.message).join("; "),
        viewerToken,
      );
      throw new AppApiError(
        message,
        code,
        statusForErrorCode(code),
        first.extensions?.details,
      );
    }
    if (!payload.data) {
      throw new AppApiError("Empty GraphQL data payload.", "UPSTREAM", 502);
    }
    return payload.data;
  }

  async function fetchPlacement(
    viewerToken: string,
  ): Promise<PlacementEnvelope> {
    const data = await graphql<{
      placementSettings?: {
        placementId?: string;
        node?: string;
        name?: string;
        settings?: unknown;
      };
    }>(viewerToken, PLACEMENT_SETTINGS_QUERY);
    const raw = data.placementSettings;
    if (!raw || typeof raw.node !== "string" || !raw.node) {
      throw new AppApiError(
        "Placement settings missing node identity.",
        "INVALID",
        502,
      );
    }
    let settingsObj: unknown = raw.settings;
    if (typeof settingsObj === "string") {
      try {
        settingsObj = JSON.parse(settingsObj);
      } catch {
        throw new AppApiError(
          "Placement settings JSON is invalid.",
          "INVALID",
          502,
        );
      }
    }
    if (!isPlainObject(settingsObj)) {
      throw new AppApiError(
        "Placement settings must be an object.",
        "INVALID",
        502,
      );
    }
    const view = settingsObj.view;
    const collection = settingsObj.collection;
    if (
      (view !== "table" &&
        view !== "board" &&
        view !== "form" &&
        view !== "aggregate") ||
      typeof collection !== "string" ||
      !collection
    ) {
      throw new AppApiError(
        "Placement settings require valid 'view' and 'collection'.",
        "INVALID",
        502,
      );
    }
    return {
      placementId: raw.placementId,
      node: raw.node,
      name: raw.name,
      settings: settingsObj as unknown as PlacementConfig,
    };
  }

  async function fetchRecordsPage(
    viewerToken: string,
    placement: PlacementEnvelope,
    offset: number,
  ): Promise<RecordPage> {
    const limit =
      typeof placement.settings.page_size === "number" &&
      placement.settings.page_size >= 1
        ? Math.floor(placement.settings.page_size)
        : DEFAULT_PAGE_SIZE;
    const data = await graphql<{ records: RecordPage }>(
      viewerToken,
      RECORDS_QUERY,
      {
        node: placement.node,
        collectionName: placement.settings.collection,
        filter: placement.settings.filter ?? null,
        sort: toGqlSort(placement.settings.sort) ?? null,
        limit,
        offset,
      },
    );
    const { records, total } = data.records;
    // The last page may have emptied since the viewer opened it.
    if (records.length === 0 && total > 0 && offset > 0) {
      const last = Math.floor((total - 1) / limit) * limit;
      if (last < offset) return fetchRecordsPage(viewerToken, placement, last);
    }
    return data.records;
  }

  async function renderActiveView(
    viewerToken: string,
    placement: PlacementEnvelope,
    offset: number,
    bannerHtml = "",
  ): Promise<Response> {
    switch (placement.settings.view) {
      case "table": {
        const page = await fetchRecordsPage(viewerToken, placement, offset);
        return htmlResponse(renderTableView(placement, page));
      }
      case "board": {
        const page = await fetchRecordsPage(viewerToken, placement, offset);
        return htmlResponse(renderBoardView(placement, page, bannerHtml));
      }
      case "form": {
        return htmlResponse(renderFormView(placement, bannerHtml));
      }
      case "aggregate": {
        const agg = placement.settings.aggregate;
        if (!agg || agg.aggregates.length === 0) {
          return htmlResponse(
            renderAlertBanner(
              "Aggregate view requires 'aggregate.aggregates' settings.",
            ),
            422,
          );
        }
        const data = await graphql<{ aggregateRecords: AggregateRow[] }>(
          viewerToken,
          AGGREGATE_RECORDS_QUERY,
          {
            node: placement.node,
            collectionName: placement.settings.collection,
            filter: placement.settings.filter ?? null,
            groupBy: toGqlGroupBy(agg.group_by) ?? null,
            aggregates: toGqlAggregates(agg.aggregates),
          },
        );
        return htmlResponse(
          renderAggregateView(placement, data.aggregateRecords),
        );
      }
    }
  }

  return async function fetch(request: Request): Promise<Response> {
    const viewerToken = request.headers.get(VIEWER_TOKEN_HEADER)?.trim() || "";
    if (!viewerToken) {
      return htmlResponse(
        renderAlertBanner("Missing viewer session token."),
        401,
      );
    }

    const url = new URL(request.url);
    const pathname = url.pathname;
    const method = request.method.toUpperCase();

    try {
      // A page opens at `/`; the document loads the view and the rest with htmx.
      if (method === "GET" && isDocumentRequest(request, pathname)) {
        return htmlResponse(await documentShell(url));
      }

      // Never read node, collection, filter, sort, view, or settings from query params.
      const placement = await fetchPlacement(viewerToken);

      if (method === "GET" && pathname === "/view") {
        const offset = parseNonNegativeInt(url.searchParams.get("offset"), 0);
        return await renderActiveView(viewerToken, placement, offset);
      }

      if (method === "POST" && pathname === "/records") {
        const submission = await parseSubmission(request);
        const recordData = extractInsertDataFromSubmission(
          placement,
          submission,
        );
        const result = await graphql<{
          insertRecord: { record: RecordItem; version: number };
        }>(viewerToken, INSERT_RECORD_MUTATION, {
          node: placement.node,
          collectionName: placement.settings.collection,
          data: recordData,
        });
        const banner = renderAlertBanner(
          `Created record ${result.insertRecord.record.id} (v${result.insertRecord.version}).`,
          "",
          "success",
        );
        return await renderActiveView(viewerToken, placement, 0, banner);
      }

      const moveMatch = /^\/records\/([^/]+)\/move$/.exec(pathname);
      if (moveMatch) {
        if (method !== "POST") {
          return htmlResponse(renderAlertBanner("Method not allowed."), 405);
        }
        const recordId = decodeURIComponent(moveMatch[1]);
        if (!UUID_RE.test(recordId)) {
          return htmlResponse(renderAlertBanner("Invalid record ID."), 400);
        }
        const board = placement.settings.board;
        if (!board || !board.column_field) {
          return htmlResponse(
            renderAlertBanner(
              "Board column_field is not configured for this Placement.",
            ),
            422,
          );
        }
        const submission = await parseSubmission(request);
        let expectedVersion: number;
        let rawColumn: unknown;
        if (submission.json) {
          expectedVersion = parseExpectedVersion(
            submission.json.expected_version,
          );
          rawColumn = submission.json.column ?? submission.json.value;
        } else {
          expectedVersion = parseExpectedVersion(
            submission.form!.get("expected_version"),
          );
          rawColumn =
            submission.form!.get("column") ?? submission.form!.get("value");
        }
        if (typeof rawColumn !== "string") {
          return htmlResponse(
            renderAlertBanner("Target column is required."),
            400,
          );
        }
        const targetValue =
          rawColumn === EMPTY_COLUMN_SENTINEL || rawColumn === ""
            ? null
            : rawColumn;
        if (
          targetValue !== null &&
          !allowsUnknownColumns(board) &&
          !board.columns?.includes(targetValue)
        ) {
          return htmlResponse(
            renderAlertBanner(`Unknown target column: ${targetValue}.`),
            400,
          );
        }

        const patch = buildMergePatch(board.column_field, targetValue);
        await graphql(viewerToken, UPDATE_RECORD_MUTATION, {
          node: placement.node,
          collectionName: placement.settings.collection,
          id: recordId,
          expectedVersion,
          patch,
        });
        const page = await fetchRecordsPage(
          viewerToken,
          placement,
          parseNonNegativeInt(url.searchParams.get("offset"), 0),
        );
        return htmlResponse(renderBoardView(placement, page));
      }

      const recordMatch = /^\/records\/([^/]+)$/.exec(pathname);
      if (recordMatch) {
        const recordId = decodeURIComponent(recordMatch[1]);
        if (!UUID_RE.test(recordId)) {
          return htmlResponse(renderAlertBanner("Invalid record ID."), 400);
        }
        const showRecord = async (bannerHtml = "") => {
          const data = await graphql<{ record: RecordItem | null }>(
            viewerToken,
            RECORD_QUERY,
            {
              node: placement.node,
              collectionName: placement.settings.collection,
              id: recordId,
            },
          );
          if (!data.record) {
            return htmlResponse(renderAlertBanner("Record not found."), 404);
          }
          return htmlResponse(
            renderRecordDrawer(placement, data.record, bannerHtml),
          );
        };
        if (method === "GET") return await showRecord();
        if (method === "POST") {
          const submission = await parseSubmission(request);
          const { expectedVersion, patch } = extractPatchFromSubmission(
            placement,
            submission,
          );
          if (Object.keys(patch).length === 0) {
            return await showRecord(renderAlertBanner("Nothing was changed."));
          }
          const updated = await graphql<{
            updateRecord: { record: RecordItem; version: number };
          }>(viewerToken, UPDATE_RECORD_MUTATION, {
            node: placement.node,
            collectionName: placement.settings.collection,
            id: recordId,
            expectedVersion,
            patch,
          });
          const banner = renderAlertBanner(
            `Saved record at v${updated.updateRecord.version}.`,
            "",
            "success",
          );
          return htmlResponse(
            renderRecordDrawer(placement, updated.updateRecord.record, banner),
            200,
            { "HX-Trigger": "cv-refresh" },
          );
        }
        return htmlResponse(renderAlertBanner("Method not allowed."), 405);
      }

      return htmlResponse(renderAlertBanner("Not found."), 404);
    } catch (err) {
      if (err instanceof AppApiError) {
        if (err.code === "VERSION_CONFLICT") {
          return htmlResponse(renderConflictBanner(err.message), 409);
        }
        return htmlResponse(
          renderAlertBanner(err.message, formatErrorDetails(err.details)),
          err.status,
        );
      }
      const msg = err instanceof Error ? err.message : String(err);
      return htmlResponse(
        renderAlertBanner(sanitizeMessage(msg, viewerToken)),
        500,
      );
    }
  };
}

export default {
  fetch: createHandler(),
};
