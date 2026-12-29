/**
 * Aidash Script SDK for TypeScript / Deno (#1655, #1866, #1657).
 *
 * Thin client over the App API (`http://api.aidash.internal/`). Safe to import
 * inside `pure` Script tools running with zero Deno permissions.
 */

import {
  AidashError,
  AppClient,
  DEFAULT_API_URL,
  getClient,
  GraphQLError,
  SchemaValidationError,
  tryConsumeMockModel,
  validateJsonSchema,
} from "./client.ts";
import { getHelp, HELP_TOPICS } from "./help.ts";
import type {
  AgentCallOptions,
  AgentStartOptions,
  AggregateRow,
  AggregateSpec,
  AidashDataQueryOptions,
  AidashDriveQueryOptions,
  AidashPeopleOptions,
  AidashSettingsOptions,
  AidashTaskQueryOptions,
  BatchOpOutcome,
  CollectionTargetOptions,
  DriveContentOptions,
  EventCancelOptions,
  EventCancelResult,
  EventEmitResult,
  EventSendLaterOptions,
  EventSendOptions,
  GenerateModelOptions,
  GenerateWithModelResult,
  JsonObject,
  JsonSchema,
  LogLevel,
  MeInfo,
  NotifyResult,
  RecordAggregateOptions,
  RecordBatchOptions,
  RecordGetOptions,
  RecordObject,
  RecordPage,
  RecordQueryOptions,
  RecordVersion,
  RecordVersionsOptions,
  RecordWriteOptions,
  RecordWriteResult,
  ScriptAgentResult,
  ScriptCallResult,
  ScriptToolInfo,
  ToolCallOptions,
  ToolGetOptions,
  WriteLogOptions,
  WriteLogResult,
} from "./types.ts";

export {
  AidashError,
  AppClient,
  DEFAULT_API_URL,
  getClient,
  getHelp as help,
  GraphQLError,
  HELP_TOPICS,
  SchemaValidationError,
  validateJsonSchema,
};
export type * from "./types.ts";

const RECORD_FIELDS = `
id
collectionId
version
data
createdBy
createdAt
updatedBy
updatedAt
deletedAt
deletedBy
purgeAfter
`;

const WRITE_ONLY_RECORD_FIELDS = `
id
collectionId
version
`;

function recordWriteSelection(writeOnly?: boolean): string {
  if (writeOnly) {
    return `record { ${WRITE_ONLY_RECORD_FIELDS} }\n          version`;
  }
  return `record { ${RECORD_FIELDS} }\n          version\n          changedFields`;
}

const DEFAULT_TASKS_SELECTION =
  "items { id threadId node threadTitle cardNumber parentId title status kanbanColumn assignedAgent createdBy startedByDuty runsScript goalJudgment completedAt deadline createdAt updatedAt } total limit offset";
const DEFAULT_RUNS_SELECTION =
  "items { id taskId threadId node agentId agentVersion status control startedAt endedAt costNanocredits unpricedCalls outputs { kind id } outputsHidden } total limit offset";
const DEFAULT_DRIVE_SELECTION =
  "files { id driveId node path version size mediaType digest indexed contentUrl } total limit offset versions { id driveId node version author taskId createdAt }";
const DEFAULT_PEOPLE_SELECTION =
  "members { subject displayName avatarUrl nodeRoles isTenantAdministrator } agents { node id version name description }";
const DEFAULT_DUTIES_SELECTION =
  "items { id node threadId name enabled halt requester triggers { id kind fromNode node topic collectionName whileBusy schedule timeZone everySeconds } firings { id triggerId source occurredAt outcome taskId runId } } total limit offset";
const DEFAULT_DECISIONS_SELECTION =
  "items { id kind node cardThreadId cardNumber waitingSince waitingSeconds link } total limit offset";
const DEFAULT_SPEND_SELECTION =
  "items { id scopeKind scopeRef period softLimitNanocredits hardLimitNanocredits spentNanocredits unpricedCalls standing windowStart nextReset } total limit offset";
const DEFAULT_SETTINGS_SELECTION =
  "viewer { subject displayName timeZone locale } tenant { name label defaultTimeZone } nodes { name label isDefault defaultTimeZone } budgets { id scopeKind scopeRef period softLimitNanocredits hardLimitNanocredits }";

function validateNonNegativeInt(value: number, name: string): number {
  if (!Number.isInteger(value) || value < 0) {
    throw new AidashError(`${name} must be a non-negative integer`, {
      code: "INVALID",
    });
  }
  return value;
}

function driveContentParams(
  path: string,
  options: DriveContentOptions,
): Record<string, string | undefined> {
  if (!path) {
    throw new AidashError("path is required", { code: "INVALID" });
  }
  const client = getClient();
  const params: Record<string, string | undefined> = {
    node: client.resolveNode(options.node, true),
    path,
  };
  if (options.version !== undefined) {
    params.version = String(validateNonNegativeInt(options.version, "version"));
  }
  return params;
}

function collectionVars(
  collection: string | undefined,
  options?: CollectionTargetOptions,
): Record<string, string> {
  if (collection !== undefined && options?.collectionId !== undefined) {
    throw new AidashError(
      "specify either collection or collectionId, not both",
      { code: "INVALID" },
    );
  }
  if (collection !== undefined) {
    return { collectionName: collection };
  }
  if (options?.collectionId !== undefined) {
    return { collectionId: options.collectionId };
  }
  throw new AidashError(
    "either collection (name) or collectionId is required",
    { code: "INVALID" },
  );
}

async function queryDataKind(
  field: string,
  options: AidashDriveQueryOptions & AidashTaskQueryOptions,
  defaultSelection: string,
): Promise<unknown> {
  const client = getClient();
  // All of the Tenant is no Node, not even the one the command runs in.
  const node =
    options.coverage === undefined
      ? client.resolveNode(options.node, false)
      : options.node;
  const argDefs: string[] = [];
  const callArgs: string[] = [];
  const variables: Record<string, unknown> = {};
  if (node !== undefined) {
    argDefs.push("$node: String");
    callArgs.push("node: $node");
    variables.node = node;
  }
  if (options.version !== undefined) {
    argDefs.push("$version: Int");
    callArgs.push("version: $version");
    variables.version = validateNonNegativeInt(options.version, "version");
  }
  if (options.filter !== undefined) {
    argDefs.push("$filter: JSON");
    callArgs.push("filter: $filter");
    variables.filter = options.filter;
  }
  if (options.sort !== undefined) {
    argDefs.push("$sort: [SortSpecInput!]");
    callArgs.push("sort: $sort");
    variables.sort = options.sort;
  }
  if (options.limit !== undefined) {
    argDefs.push("$limit: Int");
    callArgs.push("limit: $limit");
    variables.limit = options.limit;
  }
  if (options.offset !== undefined) {
    argDefs.push("$offset: Int");
    callArgs.push("offset: $offset");
    variables.offset = options.offset;
  }
  if (options.coverage !== undefined) {
    argDefs.push("$coverage: TaskCoverage!");
    callArgs.push("coverage: $coverage");
    variables.coverage = options.coverage;
  }
  const opName = field.slice(0, 1).toUpperCase() + field.slice(1);
  const header =
    argDefs.length > 0
      ? `query ${opName}(${argDefs.join(", ")})`
      : `query ${opName}`;
  const args = callArgs.length > 0 ? `(${callArgs.join(", ")})` : "";
  const selection = options.selection ?? defaultSelection;
  const sel = selection ? ` { ${selection} }` : "";
  const query = `${header} { ${field}${args}${sel} }`;
  const result = await client.graphql<Record<string, unknown>>(
    query,
    Object.keys(variables).length > 0 ? variables : undefined,
  );
  return result[field];
}

/** Versioned Collection Record operations matching #1655 GraphQL. */
export const records = {
  async query(
    collection?: string,
    options: RecordQueryOptions = {},
  ): Promise<RecordPage> {
    const client = getClient();
    const res = await client.graphql<{ records: RecordPage }>(
      `query Records(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $filter: JSON,
        $sort: [SortSpecInput!],
        $limit: Int,
        $offset: Int,
        $includeDeleted: Boolean,
        $includeReferences: [String!]
      ) {
        records(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          filter: $filter,
          sort: $sort,
          limit: $limit,
          offset: $offset,
          includeDeleted: $includeDeleted,
          includeReferences: $includeReferences
        ) {
          records { ${RECORD_FIELDS} }
          total
          limit
          offset
          references
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        filter: options.filter,
        sort: options.sort,
        limit: options.limit,
        offset: options.offset,
        includeDeleted: options.includeDeleted ?? false,
        includeReferences: options.includeReferences,
      },
    );
    return res.records;
  },

  async get(
    collection: string | undefined,
    id: string,
    options: RecordGetOptions = {},
  ): Promise<RecordObject | null> {
    const client = getClient();
    const res = await client.graphql<{ record: RecordObject | null }>(
      `query Record(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $id: ID!,
        $includeDeleted: Boolean
      ) {
        record(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          id: $id,
          includeDeleted: $includeDeleted
        ) {
          ${RECORD_FIELDS}
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        id,
        includeDeleted: options.includeDeleted ?? false,
      },
    );
    return res.record;
  },

  async versions(
    collection: string | undefined,
    recordId: string,
    options: RecordVersionsOptions = {},
  ): Promise<RecordVersion[]> {
    const client = getClient();
    const res = await client.graphql<{ recordVersions: RecordVersion[] }>(
      `query RecordVersions(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $recordId: ID!,
        $limit: Int,
        $offset: Int
      ) {
        recordVersions(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          recordId: $recordId,
          limit: $limit,
          offset: $offset
        ) {
          id
          recordId
          collectionId
          version
          changeKind
          data
          changedFields
          provenance {
            changedBy
            changedAt
            runId
            appVersionId
            scriptToolVersion
            causeEventId
          }
          evidence
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        recordId,
        limit: options.limit,
        offset: options.offset,
      },
    );
    return res.recordVersions;
  },

  async aggregate(
    collection: string | undefined,
    aggregates: AggregateSpec[],
    options: RecordAggregateOptions = {},
  ): Promise<AggregateRow[]> {
    const client = getClient();
    const res = await client.graphql<{ aggregateRecords: AggregateRow[] }>(
      `query AggregateRecords(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $filter: JSON,
        $groupBy: [GroupBySpecInput!],
        $aggregates: [AggregateSpecInput!]!
      ) {
        aggregateRecords(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          filter: $filter,
          groupBy: $groupBy,
          aggregates: $aggregates
        ) {
          groups
          totalCount
          values
          skipped
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        filter: options.filter,
        groupBy: options.groupBy,
        aggregates,
      },
    );
    return res.aggregateRecords;
  },

  async insert(
    collection: string | undefined,
    recordData: JsonObject,
    options: RecordWriteOptions = {},
  ): Promise<RecordWriteResult> {
    const client = getClient();
    const res = await client.graphql<{ insertRecord: RecordWriteResult }>(
      `mutation InsertRecord(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $data: JSON!,
        $evidence: JSON,
        $idempotencyKey: String
      ) {
        insertRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          data: $data,
          evidence: $evidence,
          idempotencyKey: $idempotencyKey
        ) {
          ${recordWriteSelection(options.writeOnly)}
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        data: recordData,
        evidence: options.evidence,
        idempotencyKey: options.idempotencyKey,
      },
    );
    return res.insertRecord;
  },

  async update(
    collection: string | undefined,
    id: string,
    expectedVersion: number,
    patch: JsonObject,
    options: RecordWriteOptions = {},
  ): Promise<RecordWriteResult> {
    const client = getClient();
    const res = await client.graphql<{ updateRecord: RecordWriteResult }>(
      `mutation UpdateRecord(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $id: ID!,
        $expectedVersion: Int!,
        $patch: JSON!,
        $evidence: JSON,
        $idempotencyKey: String
      ) {
        updateRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          id: $id,
          expectedVersion: $expectedVersion,
          patch: $patch,
          evidence: $evidence,
          idempotencyKey: $idempotencyKey
        ) {
          ${recordWriteSelection(options.writeOnly)}
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        id,
        expectedVersion,
        patch,
        evidence: options.evidence,
        idempotencyKey: options.idempotencyKey,
      },
    );
    return res.updateRecord;
  },

  async delete(
    collection: string | undefined,
    id: string,
    expectedVersion: number,
    options: RecordWriteOptions = {},
  ): Promise<RecordWriteResult> {
    const client = getClient();
    const res = await client.graphql<{ deleteRecord: RecordWriteResult }>(
      `mutation DeleteRecord(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $id: ID!,
        $expectedVersion: Int!,
        $evidence: JSON,
        $idempotencyKey: String
      ) {
        deleteRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          id: $id,
          expectedVersion: $expectedVersion,
          evidence: $evidence,
          idempotencyKey: $idempotencyKey
        ) {
          ${recordWriteSelection(options.writeOnly)}
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        id,
        expectedVersion,
        evidence: options.evidence,
        idempotencyKey: options.idempotencyKey,
      },
    );
    return res.deleteRecord;
  },

  async restore(
    collection: string | undefined,
    id: string,
    options: RecordWriteOptions = {},
  ): Promise<RecordWriteResult> {
    const client = getClient();
    const res = await client.graphql<{ restoreRecord: RecordWriteResult }>(
      `mutation RestoreRecord(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $id: ID!,
        $evidence: JSON,
        $idempotencyKey: String
      ) {
        restoreRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          id: $id,
          evidence: $evidence,
          idempotencyKey: $idempotencyKey
        ) {
          ${recordWriteSelection(options.writeOnly)}
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        id,
        evidence: options.evidence,
        idempotencyKey: options.idempotencyKey,
      },
    );
    return res.restoreRecord;
  },

  async batch(
    collection: string | undefined,
    operations: JsonObject[],
    options: RecordBatchOptions = {},
  ): Promise<BatchOpOutcome[]> {
    const client = getClient();
    const res = await client.graphql<{ batchWriteRecords: BatchOpOutcome[] }>(
      `mutation BatchWriteRecords(
        $node: String!,
        $collectionId: ID,
        $collectionName: String,
        $operations: JSON!,
        $idempotencyKey: String
      ) {
        batchWriteRecords(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          operations: $operations,
          idempotencyKey: $idempotencyKey
        ) {
          changeKind
          record { ${options.writeOnly ? WRITE_ONLY_RECORD_FIELDS : RECORD_FIELDS} }
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        operations,
        idempotencyKey: options.idempotencyKey,
      },
    );
    return res.batchWriteRecords;
  },
};

/** Unified `aidash.data` namespace: `records` plus the 8 read-only Aidash data kinds. */
export const data = {
  records,
  tasks: (options: AidashTaskQueryOptions = {}) =>
    queryDataKind("tasks", options, DEFAULT_TASKS_SELECTION),
  runs: (options: AidashDataQueryOptions = {}) =>
    queryDataKind("runs", options, DEFAULT_RUNS_SELECTION),
  drive: (options: AidashDriveQueryOptions = {}) =>
    queryDataKind("drive", options, DEFAULT_DRIVE_SELECTION),
  async driveContent(
    path: string,
    options: DriveContentOptions = {},
  ): Promise<Uint8Array> {
    const params = driveContentParams(path, options);
    const client = getClient();
    const response = await client.getContentResponse(
      "/api/app/drive/content",
      params,
    );
    return new Uint8Array(await response.arrayBuffer());
  },
  async driveContentStream(
    path: string,
    options: DriveContentOptions = {},
  ): Promise<ReadableStream<Uint8Array>> {
    const params = driveContentParams(path, options);
    const client = getClient();
    const response = await client.getContentResponse(
      "/api/app/drive/content",
      params,
    );
    if (!response.body) {
      throw new AidashError("empty response body from drive content endpoint", {
        code: "INVALID_RESPONSE",
      });
    }
    return response.body;
  },
  people: (options: AidashPeopleOptions = {}) =>
    queryDataKind(
      "people",
      { node: options.node, selection: options.selection },
      DEFAULT_PEOPLE_SELECTION,
    ),
  duties: (options: AidashDataQueryOptions = {}) =>
    queryDataKind("duties", options, DEFAULT_DUTIES_SELECTION),
  decisions: (options: AidashDataQueryOptions = {}) =>
    queryDataKind("decisions", options, DEFAULT_DECISIONS_SELECTION),
  spend: (options: AidashDataQueryOptions = {}) =>
    queryDataKind("spend", options, DEFAULT_SPEND_SELECTION),
  settings: (options: AidashSettingsOptions = {}) =>
    queryDataKind(
      "settings",
      { node: options.node, selection: options.selection },
      DEFAULT_SETTINGS_SELECTION,
    ),
};

/** Event publishing and scheduling operations matching `emitEvent` / `cancelEvent`. */
export const events = {
  async send(
    topic: string,
    payload: unknown,
    options: EventSendOptions = {},
  ): Promise<EventEmitResult> {
    if (!topic.trim()) {
      throw new AidashError("topic is required", { code: "INVALID" });
    }
    const client = getClient();
    const res = await client.graphql<{ emitEvent: EventEmitResult }>(
      `mutation EmitEvent(
        $node: String!,
        $topic: String!,
        $payload: JSON!,
        $key: String,
        $idempotencyKey: String,
        $deliverAt: String
      ) {
        emitEvent(
          node: $node,
          topic: $topic,
          payload: $payload,
          key: $key,
          idempotencyKey: $idempotencyKey,
          deliverAt: $deliverAt
        ) {
          eventId
          delayed
          deliverAt
          receivers
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        topic,
        payload,
        key: options.key,
        idempotencyKey: options.idempotencyKey,
      },
    );
    return res.emitEvent;
  },

  async sendLater(
    topic: string,
    payload: unknown,
    options: EventSendLaterOptions,
  ): Promise<EventEmitResult> {
    if (!topic.trim()) {
      throw new AidashError("topic is required", { code: "INVALID" });
    }
    if (!options.key || !options.key.trim() || options.key.includes("\0")) {
      throw new AidashError("key is required for delayed events", {
        code: "INVALID",
      });
    }
    const hasDelay = options.delaySeconds !== undefined;
    const hasDeliverAt = options.deliverAt !== undefined;
    if (hasDelay === hasDeliverAt) {
      throw new AidashError(
        "specify exactly one of delaySeconds or deliverAt",
        { code: "INVALID" },
      );
    }
    let resolvedDeliverAt: string;
    if (hasDelay) {
      const secs = options.delaySeconds as number;
      if (!Number.isInteger(secs) || secs < 0) {
        throw new AidashError("delaySeconds must be a non-negative integer", {
          code: "INVALID",
        });
      }
      resolvedDeliverAt = new Date(Date.now() + secs * 1000).toISOString();
    } else {
      resolvedDeliverAt = options.deliverAt as string;
    }
    const client = getClient();
    const res = await client.graphql<{ emitEvent: EventEmitResult }>(
      `mutation EmitEvent(
        $node: String!,
        $topic: String!,
        $payload: JSON!,
        $key: String,
        $idempotencyKey: String,
        $deliverAt: String
      ) {
        emitEvent(
          node: $node,
          topic: $topic,
          payload: $payload,
          key: $key,
          idempotencyKey: $idempotencyKey,
          deliverAt: $deliverAt
        ) {
          eventId
          delayed
          deliverAt
          receivers
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        topic,
        payload,
        key: options.key,
        idempotencyKey: options.idempotencyKey,
        deliverAt: resolvedDeliverAt,
      },
    );
    return res.emitEvent;
  },

  async cancel(
    topic: string,
    key: string,
    options: EventCancelOptions = {},
  ): Promise<EventCancelResult> {
    if (!topic.trim()) {
      throw new AidashError("topic is required", { code: "INVALID" });
    }
    if (!key || !key.trim() || key.includes("\0")) {
      throw new AidashError("key is required", { code: "INVALID" });
    }
    const client = getClient();
    const res = await client.graphql<{ cancelEvent: EventCancelResult }>(
      `mutation CancelEvent($node: String!, $topic: String!, $key: String!) {
        cancelEvent(node: $node, topic: $topic, key: $key) {
          cancelled
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        topic,
        key,
      },
    );
    return res.cancelEvent;
  },
};

/** Inspect and invoke pinned registered Script tools (`scriptTool`, `callScriptTool`). */
export const tools = {
  async get(
    id: string,
    version: string,
    options: ToolGetOptions = {},
  ): Promise<ScriptToolInfo> {
    if (!id) {
      throw new AidashError("script tool id is required", { code: "INVALID" });
    }
    if (!version) {
      throw new AidashError("script tool version is required", {
        code: "INVALID",
      });
    }
    const client = getClient();
    const res = await client.graphql<{ scriptTool: ScriptToolInfo }>(
      `query ScriptTool($node: String!, $id: String!, $version: String!) {
        scriptTool(node: $node, id: $id, version: $version) {
          id
          version
          language
          replay
          declaredEffects
          pure
          inputSchema
          outputSchema
          image
          bundledApp
          dependencies
          tests
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        id,
        version,
      },
    );
    return res.scriptTool;
  },

  /**
   * Runs the tool and returns its output. Throws `AidashError` when the call did
   * not succeed: `code` is `SCRIPT_TOOL_<STATUS>`, `details` the call record.
   */
  async call(
    ref: string,
    input: unknown,
    idempotencyKey?: string,
    options: ToolCallOptions = {},
  ): Promise<unknown> {
    if (!ref) {
      throw new AidashError("tool ref is required (e.g. name@version)", {
        code: "INVALID",
      });
    }
    const client = getClient();
    const res = await client.graphql<{ callScriptTool: ScriptCallResult }>(
      `mutation CallScriptTool(
        $node: String!,
        $toolRef: String!,
        $input: JSON,
        $idempotencyKey: String
      ) {
        callScriptTool(
          node: $node,
          toolRef: $toolRef,
          input: $input,
          idempotencyKey: $idempotencyKey
        ) {
          invocationId
          tool
          status
          deduplicated
          replay
          imageDigest
          output
          error
          logs
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        toolRef: ref,
        input,
        idempotencyKey,
      },
    );
    const result = res.callScriptTool;
    if (result.status !== "succeeded") {
      throw new AidashError(
        `Script tool ${ref} did not succeed: ${
          result.error ?? `the call is ${result.status}`
        }`,
        {
          code: `SCRIPT_TOOL_${result.status.toUpperCase()}`,
          details: result,
        },
      );
    }
    return result.output;
  },
};

/** Single-shot catalog-approved model invocation (`generateWithModel`) with mock support. */
export const model = {
  async generate(
    modelName: string,
    input: unknown,
    schema?: JsonSchema,
    idempotencyKey?: string,
    options: GenerateModelOptions = {},
  ): Promise<unknown> {
    if (!modelName) {
      throw new AidashError(
        "model name is required (there is no default model)",
        { code: "INVALID" },
      );
    }
    if (
      options.maxOutputTokens !== undefined &&
      (!Number.isInteger(options.maxOutputTokens) ||
        options.maxOutputTokens <= 0)
    ) {
      throw new AidashError("maxOutputTokens must be a positive integer", {
        code: "INVALID",
      });
    }
    const mock = tryConsumeMockModel(modelName);
    if (mock.mocked) {
      if (schema !== undefined) {
        validateJsonSchema(mock.value, schema);
      }
      return mock.value;
    }
    const client = getClient();
    const gqlInput: Record<string, unknown> = {
      node: client.resolveNode(options.node, true),
      model: modelName,
      input,
    };
    if (options.instructions !== undefined) {
      gqlInput.instructions = options.instructions;
    }
    if (schema !== undefined) {
      gqlInput.schema = schema;
    }
    if (options.maxOutputTokens !== undefined) {
      gqlInput.maxOutputTokens = options.maxOutputTokens;
    }
    const effectiveRetryKey = options.retryKey ?? idempotencyKey;
    if (effectiveRetryKey !== undefined) {
      gqlInput.retryKey = effectiveRetryKey;
    }
    const res = await client.graphql<{
      generateWithModel: GenerateWithModelResult;
    }>(
      `mutation GenerateWithModel($input: GenerateWithModelInput!) {
        generateWithModel(input: $input) {
          modelCallId
          model
          text
          structuredOutput
          inputTokens
          outputTokens
        }
      }`,
      { input: gqlInput },
    );
    const result = res.generateWithModel;
    if (schema !== undefined) {
      const output =
        result && typeof result === "object" ? result.structuredOutput : null;
      validateJsonSchema(output, schema);
      return output;
    }
    if (result && typeof result === "object") {
      if (
        result.structuredOutput !== null &&
        result.structuredOutput !== undefined
      ) {
        return result.structuredOutput;
      }
      if ("text" in result) {
        return result.text;
      }
    }
    return result;
  },
};

const AGENT_RESULT_FIELDS = `
taskId
runId
status
eventTopic
eventKey
output
outputText
topologyParticipantAdded
`;

function validateAgentTarget(options: AgentCallOptions): void {
  const hasAgent = options.agent !== undefined;
  const hasPolicy = options.policyId !== undefined;
  if (hasAgent === hasPolicy) {
    throw new AidashError("specify either agent or policyId, not both", {
      code: "INVALID",
    });
  }
  if (hasAgent && options.draft !== undefined) {
    throw new AidashError("draft is only valid with policyId, not with agent", {
      code: "INVALID",
    });
  }
  if (!options.title) {
    throw new AidashError("title is required", { code: "INVALID" });
  }
  if (!options.prompt) {
    throw new AidashError("prompt is required", { code: "INVALID" });
  }
}

function buildAgentInput(
  node: string,
  options: AgentCallOptions & { eventKey?: string },
): Record<string, unknown> {
  const gqlInput: Record<string, unknown> = {
    node,
    title: options.title,
    prompt: options.prompt,
  };
  if (options.agent !== undefined) gqlInput.agent = options.agent;
  if (options.policyId !== undefined) gqlInput.policyId = options.policyId;
  if (options.reason !== undefined) gqlInput.reason = options.reason;
  if (options.draft !== undefined) gqlInput.draft = options.draft;
  if (options.outputSchema !== undefined) {
    gqlInput.outputSchema = options.outputSchema;
  }
  if (options.eventKey !== undefined) gqlInput.eventKey = options.eventKey;
  if (options.threadId !== undefined) gqlInput.threadId = options.threadId;
  if (options.idempotencyKey !== undefined) {
    gqlInput.idempotencyKey = options.idempotencyKey;
  }
  return gqlInput;
}

/** Run or start approved Registry Agents and Generated Agents (`runAgent`, `startAgent`). */
export const agent = {
  async run(options: AgentCallOptions): Promise<ScriptAgentResult> {
    validateAgentTarget(options);
    if (
      options.timeoutSecs !== undefined &&
      (!Number.isInteger(options.timeoutSecs) || options.timeoutSecs <= 0)
    ) {
      throw new AidashError("timeoutSecs must be a positive integer", {
        code: "INVALID",
      });
    }
    const client = getClient();
    const res = await client.graphql<{ runAgent: ScriptAgentResult }>(
      `mutation RunAgent($input: ScriptAgentCallInput!, $timeoutSecs: Int) {
        runAgent(input: $input, timeoutSecs: $timeoutSecs) {
          ${AGENT_RESULT_FIELDS}
        }
      }`,
      {
        input: buildAgentInput(client.resolveNode(options.node, true), options),
        timeoutSecs: options.timeoutSecs,
      },
    );
    if (
      options.outputSchema !== undefined &&
      res.runAgent &&
      "output" in res.runAgent
    ) {
      validateJsonSchema(res.runAgent.output, options.outputSchema);
    }
    return res.runAgent;
  },

  async start(options: AgentStartOptions): Promise<ScriptAgentResult> {
    validateAgentTarget(options);
    if (
      !options.eventKey ||
      !options.eventKey.trim() ||
      options.eventKey.includes("\0")
    ) {
      throw new AidashError("eventKey is required for agent.start", {
        code: "INVALID",
      });
    }
    const client = getClient();
    const res = await client.graphql<{ startAgent: ScriptAgentResult }>(
      `mutation StartAgent($input: ScriptAgentCallInput!) {
        startAgent(input: $input) {
          ${AGENT_RESULT_FIELDS}
        }
      }`,
      {
        input: buildAgentInput(client.resolveNode(options.node, true), options),
      },
    );
    return res.startAgent;
  },
};

/**
 * Send a notice to the acting person's bell (`notify` Declared Effect). A repeat
 * with the same `idempotencyKey` sends nothing and returns the first notice's ID. The
 * key belongs to the person and the Duty, so another firing may repeat it.
 */
export async function notify(
  title: string,
  body: string,
  link?: string,
  options: { idempotencyKey?: string } = {},
): Promise<NotifyResult> {
  if (!title) {
    throw new AidashError("title is required", { code: "INVALID" });
  }
  const client = getClient();
  const res = await client.graphql<{ notify: NotifyResult }>(
    `mutation Notify($title: String!, $body: String!, $link: String, $idempotencyKey: String) {
      notify(title: $title, body: $body, link: $link, idempotencyKey: $idempotencyKey) {
        id
        createdAt
        deduplicated
      }
    }`,
    { title, body, link, idempotencyKey: options.idempotencyKey },
  );
  return res.notify;
}

/** Return `{ tenant, subject }` for the acting identity. */
export async function me(): Promise<MeInfo> {
  const client = getClient();
  const res = await client.graphql<{ me: MeInfo }>(
    "query Me { me { tenant subject } }",
  );
  return res.me;
}

function emitLog(
  level: LogLevel,
  message: string,
  fields?: Record<string, unknown>,
): void {
  const record: Record<string, unknown> = {
    ts: new Date().toISOString(),
    level,
    message,
    ...(fields ?? {}),
  };
  console.error(JSON.stringify(record));
}

const MAX_LOG_MESSAGE_BYTES = 8192;
const textEncoder = new TextEncoder();

/** Structured JSON logs written to stderr or recorded via GraphQL `writeLog`. */
export const log = {
  debug: (message: string, fields?: Record<string, unknown>) =>
    emitLog("debug", message, fields),
  info: (message: string, fields?: Record<string, unknown>) =>
    emitLog("info", message, fields),
  warn: (message: string, fields?: Record<string, unknown>) =>
    emitLog("warn", message, fields),
  error: (message: string, fields?: Record<string, unknown>) =>
    emitLog("error", message, fields),
  async write(
    level: LogLevel,
    message: string,
    options: WriteLogOptions = {},
  ): Promise<WriteLogResult> {
    if (
      !message ||
      textEncoder.encode(message).length > MAX_LOG_MESSAGE_BYTES ||
      message.includes("\0")
    ) {
      throw new AidashError(
        `log message must be 1..=${MAX_LOG_MESSAGE_BYTES} bytes without NUL`,
        { code: "INVALID" },
      );
    }
    const gqlInput: Record<string, unknown> = { level, message };
    if (options.fields !== undefined) {
      gqlInput.fields = options.fields;
    }
    const client = getClient();
    const res = await client.graphql<{ writeLog: WriteLogResult }>(
      `mutation WriteLog($input: WriteLogInput!) {
        writeLog(input: $input) {
          recorded
          timestamp
        }
      }`,
      { input: gqlInput },
    );
    return res.writeLog;
  },
};
