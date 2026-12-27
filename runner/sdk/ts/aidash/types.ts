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
  changedFields?: string[];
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
  /** The key had sent this notice before, so nothing was sent now. */
  deduplicated: boolean;
}

/** Result returned by `events.send(...)` and `events.sendLater(...)` (`emitEvent`). */
export interface EventEmitResult {
  eventId: string;
  delayed: boolean;
  deliverAt: string | null;
  receivers: number;
}

/** Result returned by `events.cancel(...)` (`cancelEvent`). */
export interface EventCancelResult {
  cancelled: boolean;
}

/** Metadata returned by `tools.get(...)` (`scriptTool`). */
export interface ScriptToolInfo {
  id: string;
  version: string;
  language: string;
  replay: string;
  declaredEffects: string[];
  pure: boolean;
  inputSchema: JsonValue;
  outputSchema: JsonValue;
  image: string | null;
  bundledApp: string | null;
  dependencies: JsonValue;
  tests: JsonValue;
}

/** Result returned by `callScriptTool`. */
export interface ScriptCallResult {
  invocationId: string;
  tool: string;
  status: string;
  deduplicated: boolean;
  replay: string;
  imageDigest: string | null;
  output: JsonValue | null;
  error: string | null;
  logs: JsonValue;
}

/** Result returned by `generateWithModel`. */
export interface GenerateWithModelResult {
  modelCallId: string;
  model: string;
  text: string;
  structuredOutput: JsonValue | null;
  inputTokens: number;
  outputTokens: number;
}

/** Result returned by `agent.run(...)` and `agent.start(...)` (`ScriptAgentResultObject`). */
export interface ScriptAgentResult {
  taskId: string;
  runId: string | null;
  status: string;
  eventTopic: string | null;
  eventKey: string | null;
  output: JsonValue | null;
  outputText: string | null;
  topologyParticipantAdded: boolean;
}

/** Result returned by `log.write(...)` (`writeLog`). */
export interface WriteLogResult {
  recorded: boolean;
  timestamp: string;
}

/** Log level accepted by `writeLog`. */
export type LogLevel = "debug" | "info" | "warn" | "error";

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
  /** Request only identifiers and version so write-only callers succeed without `records:read`. */
  writeOnly?: boolean;
}

/** Options for `data.records.batch`. */
export interface RecordBatchOptions extends CollectionTargetOptions {
  idempotencyKey?: string;
  /** Request only identifiers and version so write-only callers succeed without `records:read`. */
  writeOnly?: boolean;
}

/** Options for read-only Aidash data queries (#1866). */
export interface AidashDataQueryOptions {
  node?: string;
  filter?: JsonObject;
  sort?: SortSpec[];
  limit?: number;
  offset?: number;
  selection?: string;
}

/** Options for `data.tasks`. */
export interface AidashTaskQueryOptions extends AidashDataQueryOptions {
  /**
   * `COMPLETE` gives every Task of the Tenant or is refused. It takes no
   * `node`, `filter` or `sort`.
   */
  coverage?: "VISIBLE" | "COMPLETE";
}

/** Options for `data.drive`. */
export interface AidashDriveQueryOptions extends AidashDataQueryOptions {
  version?: number;
}

/** Options for `data.people`. */
export interface AidashPeopleOptions {
  node?: string;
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
  version?: number;
}

/** Options for `events.send`. */
export interface EventSendOptions {
  node?: string;
  key?: string;
  idempotencyKey?: string;
}

/** Options for `events.sendLater` (`emitEvent` with `deliverAt`). */
export interface EventSendLaterOptions {
  node?: string;
  key: string;
  delaySeconds?: number;
  deliverAt?: string;
  idempotencyKey?: string;
}

/** Options for `events.cancel`. */
export interface EventCancelOptions {
  node?: string;
}

/** Options for `tools.get`. */
export interface ToolGetOptions {
  node?: string;
}

/** Options for `tools.call`. */
export interface ToolCallOptions {
  node?: string;
}

/** Options for `model.generate` (`GenerateWithModelInput`). */
export interface GenerateModelOptions {
  node?: string;
  instructions?: string;
  maxOutputTokens?: number;
  retryKey?: string;
}

/** Target specification for `agent.run` (`ScriptAgentCallInput`). */
export interface AgentCallOptions {
  /** Registry Agent pin (`<id>@<version>`, mutually exclusive with `policyId`). */
  agent?: string;
  /** Generation Policy id for a Generated Agent (mutually exclusive with `agent`). */
  policyId?: string;
  /** Required explanation when requesting a Generated Agent. */
  reason?: string;
  /** Optional Generation Policy draft JSON (valid only with `policyId`). */
  draft?: JsonObject;
  title: string;
  prompt: string;
  outputSchema?: JsonSchema;
  threadId?: string;
  node?: string;
  idempotencyKey?: string;
  timeoutSecs?: number;
}

/** Options for `agent.start` (requires `eventKey` for `agent.completed`). */
export interface AgentStartOptions
  extends Omit<AgentCallOptions, "timeoutSecs"> {
  /** Key of the `agent.completed` event that carries the answer. */
  eventKey: string;
}

/** Options for `log.write` (`WriteLogInput`). */
export interface WriteLogOptions {
  /** At most 8 KiB of JSON. */
  fields?: JsonObject;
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
