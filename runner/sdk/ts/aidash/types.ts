/**
 * Shared TypeScript types for the Aidash Script SDK (#1655, #1866, #1657).
 */

/** Arbitrary JSON value. */
export type JsonValue =
  | string
  | number
  | boolean
  | null
  | JsonValue[]
  | { [key: string]: JsonValue };

/** JSON object map. */
export type JsonObject = { [key: string]: JsonValue };

/** JSON Schema object or boolean accepted by `model.generate` and `agent.run`. */
export type JsonSchema = boolean | { [key: string]: unknown };

/** Scalar field value types for explicit Record sorting and aggregation (#1655). */
export type FieldValueType =
  | "TEXT"
  | "NUMBER"
  | "INTEGER"
  | "BOOLEAN"
  | "DATETIME";

/** Sort direction for Record queries. */
export type SortDirection = "ASC" | "DESC";

/** Aggregate operator for Record aggregations. */
export type AggregateOp = "COUNT" | "SUM" | "AVG" | "MIN" | "MAX";

/** Mutation change kind recorded on immutable Record versions. */
export type ChangeKind = "INSERTED" | "UPDATED" | "DELETED" | "RESTORED";

/** Sort specification input matching `SortSpecInput` in #1655 GraphQL. */
export interface SortSpec {
  field: string;
  valueType: FieldValueType;
  direction: SortDirection;
}

/** Group-by specification input matching `GroupBySpecInput` in #1655 GraphQL. */
export interface GroupBySpec {
  field: string;
  valueType: FieldValueType;
}

/** Aggregate specification input matching `AggregateSpecInput` in #1655 GraphQL. */
export interface AggregateSpec {
  name: string;
  op: AggregateOp;
  field?: string;
  valueType?: FieldValueType;
}

/** Evidence reference attached to a Record write. */
export interface EvidenceRef {
  kind: string;
  id: string;
  [key: string]: unknown;
}

/** A single versioned Collection Record. */
export interface RecordObject {
  id: string;
  collectionId: string;
  version: number;
  data: JsonValue;
  createdBy: string;
  createdAt: string;
  updatedBy: string;
  updatedAt: string;
  deletedAt: string | null;
  deletedBy: string | null;
  purgeAfter: string | null;
}

/** Paged result from `data.records.query`. */
export interface RecordPage {
  records: RecordObject[];
  total: number;
  limit: number;
  offset: number;
  references: JsonValue;
}

/** Provenance metadata recorded on a Record version. */
export interface WriteProvenance {
  changedBy: string;
  changedAt: string;
  runId: string | null;
  appVersionId: string | null;
  scriptToolVersion: string | null;
  causeEventId: string | null;
}

/** Immutable historical snapshot of a Record. */
export interface RecordVersion {
  id: string;
  recordId: string;
  collectionId: string;
  version: number;
  changeKind: ChangeKind;
  data: JsonValue;
  changedFields: string[];
  provenance: WriteProvenance;
  evidence: JsonValue;
}

/** One row returned by `data.records.aggregate`. */
export interface AggregateRow {
  groups: JsonValue;
  totalCount: number;
  values: JsonValue;
  skipped: JsonValue;
}

/** Write outcome returned by insert/update/delete/restore. */
export interface RecordWriteResult {
  record: RecordObject;
  version: number;
  changedFields: string[];
}

/** Outcome of one operation inside `data.records.batch`. */
export interface BatchOpOutcome {
  changeKind: ChangeKind;
  record: RecordObject;
}

/** Identity returned by `aidash.me()`. */
export interface MeInfo {
  tenant: string;
  subject: string;
}

/** Result returned by `aidash.notify(...)`. */
export interface NotifyResult {
  id: string;
  createdAt: string;
}

/** Result returned by `events.send(...)`. */
export interface EventSendResult {
  id: string;
  topic: string;
  status: string;
}

/** Result returned by `events.sendLater(...)`. */
export interface EventScheduleResult extends EventSendResult {
  runAt: string | null;
}

/** Result returned by `events.cancel(...)`. */
export interface EventCancelResult {
  id: string;
  cancelled: boolean;
}

/** Result returned by `agent.run(...)`. */
export interface AgentRunResult {
  runId: string;
  output: unknown;
  status: string;
}

/** Result returned by `agent.start(...)`. */
export interface AgentStartResult {
  runId: string;
  key: string;
  status: string;
}

/** Options shared by Collection Record operations. */
export interface CollectionTargetOptions {
  /** Target Node identifier (defaults to `AIDASH_NODE` if set). */
  node?: string;
  /** Target Collection UUID (mutually exclusive with Collection name). */
  collectionId?: string;
}

/** Options for `data.records.query`. */
export interface RecordQueryOptions extends CollectionTargetOptions {
  filter?: JsonObject;
  sort?: SortSpec[];
  limit?: number;
  offset?: number;
  includeDeleted?: boolean;
  includeReferences?: string[];
}

/** Options for `data.records.get`. */
export interface RecordGetOptions extends CollectionTargetOptions {
  includeDeleted?: boolean;
}

/** Options for `data.records.versions`. */
export interface RecordVersionsOptions extends CollectionTargetOptions {
  limit?: number;
  offset?: number;
}

/** Options for `data.records.aggregate`. */
export interface RecordAggregateOptions extends CollectionTargetOptions {
  filter?: JsonObject;
  groupBy?: GroupBySpec[];
}

/** Options for Record mutations (`insert`, `update`, `delete`, `restore`). */
export interface RecordWriteOptions extends CollectionTargetOptions {
  evidence?: EvidenceRef[];
  idempotencyKey?: string;
}

/** Options for `data.records.batch`. */
export interface RecordBatchOptions extends CollectionTargetOptions {
  idempotencyKey?: string;
}

/** Options for read-only Aidash data queries (#1866). */
export interface AidashDataQueryOptions {
  node?: string;
  filter?: JsonObject;
  limit?: number;
  offset?: number;
  selection?: string;
}

/** Options for `data.settings`. */
export interface AidashSettingsOptions {
  node?: string;
  selection?: string;
}

/** Options for `data.driveContent` and `data.driveContentStream`. */
export interface DriveContentOptions {
  node?: string;
}

/** Options for `events.send`. */
export interface EventSendOptions {
  node?: string;
  key?: string;
  idempotencyKey?: string;
}

/** Options for `events.sendLater`. */
export interface EventSendLaterOptions extends EventSendOptions {
  delaySeconds?: number;
  runAt?: string;
}

/** Options for `events.cancel`. */
export interface EventCancelOptions {
  node?: string;
  idempotencyKey?: string;
}

/** Target specification for `agent.run` and `agent.start`. */
export interface AgentCallOptions {
  /** Registry Agent ref (mutually exclusive with `policy`). */
  agent?: string;
  /** Generation Policy name for a Generated Agent (mutually exclusive with `agent`). */
  policy?: string;
  /** Draft instructions/model/tools required when `policy` is set. */
  draft?: JsonObject;
  input?: unknown;
  schema?: JsonSchema;
  node?: string;
  idempotencyKey?: string;
}

/** Options for `agent.start` (adds required event correlation `key`). */
export interface AgentStartOptions extends AgentCallOptions {
  key: string;
}

/** Client configuration overrides for `AppClient`. */
export interface AppClientOptions {
  apiUrl?: string;
  token?: string;
  node?: string;
}

/** Structured GraphQL error entry from the App API. */
export interface GraphQLErrorEntry {
  message?: string;
  extensions?: {
    code?: string;
    details?: unknown;
    [key: string]: unknown;
  };
  [key: string]: unknown;
}

/** All valid `help()` topic names. */
export type HelpTopic =
  | "data"
  | "records"
  | "events"
  | "tools"
  | "model"
  | "agent"
  | "notify"
  | "me"
  | "log"
  | "effects"
  | "examples";
