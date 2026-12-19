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
  AgentRunResult,
  AgentStartOptions,
  AgentStartResult,
  AggregateRow,
  AggregateSpec,
  AidashDataQueryOptions,
  AidashSettingsOptions,
  BatchOpOutcome,
  CollectionTargetOptions,
  DriveContentOptions,
  EventCancelOptions,
  EventCancelResult,
  EventScheduleResult,
  EventSendLaterOptions,
  EventSendOptions,
  EventSendResult,
  JsonObject,
  JsonSchema,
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

const DEFAULT_PAGE_SELECTION = "items total limit offset";
const DEFAULT_OBJECT_SELECTION = "data";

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
  options: AidashDataQueryOptions = {},
  defaultSelection = DEFAULT_PAGE_SELECTION,
): Promise<unknown> {
  const client = getClient();
  const node = client.resolveNode(options.node, false);
  const argDefs: string[] = [];
  const callArgs: string[] = [];
  const variables: Record<string, unknown> = {};
  if (node !== undefined) {
    argDefs.push("$node: String");
    callArgs.push("node: $node");
    variables.node = node;
  }
  if (options.filter !== undefined) {
    argDefs.push("$filter: JSON");
    callArgs.push("filter: $filter");
    variables.filter = options.filter;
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
        $evidence: JSON
      ) {
        insertRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          data: $data,
          evidence: $evidence
        ) {
          record { ${RECORD_FIELDS} }
          version
          changedFields
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        data: recordData,
        evidence: options.evidence,
      },
      options.idempotencyKey,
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
        $evidence: JSON
      ) {
        updateRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          id: $id,
          expectedVersion: $expectedVersion,
          patch: $patch,
          evidence: $evidence
        ) {
          record { ${RECORD_FIELDS} }
          version
          changedFields
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        id,
        expectedVersion,
        patch,
        evidence: options.evidence,
      },
      options.idempotencyKey,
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
        $evidence: JSON
      ) {
        deleteRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          id: $id,
          expectedVersion: $expectedVersion,
          evidence: $evidence
        ) {
          record { ${RECORD_FIELDS} }
          version
          changedFields
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        id,
        expectedVersion,
        evidence: options.evidence,
      },
      options.idempotencyKey,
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
        $evidence: JSON
      ) {
        restoreRecord(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          id: $id,
          evidence: $evidence
        ) {
          record { ${RECORD_FIELDS} }
          version
          changedFields
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        id,
        evidence: options.evidence,
      },
      options.idempotencyKey,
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
        $operations: JSON!
      ) {
        batchWriteRecords(
          node: $node,
          collectionId: $collectionId,
          collectionName: $collectionName,
          operations: $operations
        ) {
          changeKind
          record { ${RECORD_FIELDS} }
        }
      }`,
      {
        node: client.resolveNode(options.node, true),
        ...collectionVars(collection, options),
        operations,
      },
      options.idempotencyKey,
    );
    return res.batchWriteRecords;
  },
};

/** Unified `aidash.data` namespace: `records` plus the 8 read-only Aidash data kinds. */
export const data = {
  records,
  tasks: (options?: AidashDataQueryOptions) => queryDataKind("tasks", options),
  runs: (options?: AidashDataQueryOptions) => queryDataKind("runs", options),
  drive: (options?: AidashDataQueryOptions) => queryDataKind("drive", options),
  async driveContent(
    versionId: string,
    options: DriveContentOptions = {},
  ): Promise<Uint8Array> {
    if (!versionId) {
      throw new AidashError("versionId is required", { code: "INVALID" });
    }
    const client = getClient();
    const response = await client.getContentResponse("/api/app/drive/content", {
      version_id: versionId,
      node: client.resolveNode(options.node, false),
    });
    return new Uint8Array(await response.arrayBuffer());
  },
  async driveContentStream(
    versionId: string,
    options: DriveContentOptions = {},
  ): Promise<ReadableStream<Uint8Array>> {
    if (!versionId) {
      throw new AidashError("versionId is required", { code: "INVALID" });
    }
    const client = getClient();
    const response = await client.getContentResponse("/api/app/drive/content", {
      version_id: versionId,
      node: client.resolveNode(options.node, false),
    });
    if (!response.body) {
      throw new AidashError("empty response body from drive content endpoint", {
        code: "INVALID_RESPONSE",
      });
    }
    return response.body;
  },
  people: (options?: AidashDataQueryOptions) =>
    queryDataKind("people", options),
  duties: (options?: AidashDataQueryOptions) =>
    queryDataKind("duties", options),
  decisions: (options?: AidashDataQueryOptions) =>
    queryDataKind("decisions", options),
  spend: (options?: AidashDataQueryOptions) => queryDataKind("spend", options),
  settings: (options: AidashSettingsOptions = {}) =>
    queryDataKind("settings", options, DEFAULT_OBJECT_SELECTION),
};

/** Event publishing and scheduling operations. */
export const events = {
  async send(
    topic: string,
    payload: unknown,
    options: EventSendOptions = {},
  ): Promise<EventSendResult> {
    if (!topic) {
      throw new AidashError("topic is required", { code: "INVALID" });
    }
    const client = getClient();
    const res = await client.graphql<{ sendEvent: EventSendResult }>(
      `mutation SendEvent(
        $node: String,
        $topic: String!,
        $payload: JSON!,
        $key: String,
        $idempotencyKey: String
      ) {
        sendEvent(
          node: $node,
          topic: $topic,
          payload: $payload,
          key: $key,
          idempotencyKey: $idempotencyKey
        ) {
          id
          topic
          status
        }
      }`,
      {
        node: client.resolveNode(options.node, false),
        topic,
        payload,
        key: options.key,
        idempotencyKey: options.idempotencyKey,
      },
      options.idempotencyKey,
    );
    return res.sendEvent;
  },

  async sendLater(
    topic: string,
    payload: unknown,
    options: EventSendLaterOptions = {},
  ): Promise<EventScheduleResult> {
    if (!topic) {
      throw new AidashError("topic is required", { code: "INVALID" });
    }
    const hasDelay = options.delaySeconds !== undefined;
    const hasRunAt = options.runAt !== undefined;
    if (hasDelay === hasRunAt) {
      throw new AidashError("specify exactly one of delaySeconds or runAt", {
        code: "INVALID",
      });
    }
    if (hasDelay && (options.delaySeconds as number) < 0) {
      throw new AidashError("delaySeconds must be non-negative", {
        code: "INVALID",
      });
    }
    const client = getClient();
    const res = await client.graphql<{ sendEventLater: EventScheduleResult }>(
      `mutation SendEventLater(
        $node: String,
        $topic: String!,
        $payload: JSON!,
        $delaySeconds: Int,
        $runAt: String,
        $key: String,
        $idempotencyKey: String
      ) {
        sendEventLater(
          node: $node,
          topic: $topic,
          payload: $payload,
          delaySeconds: $delaySeconds,
          runAt: $runAt,
          key: $key,
          idempotencyKey: $idempotencyKey
        ) {
          id
          topic
          status
          runAt
        }
      }`,
      {
        node: client.resolveNode(options.node, false),
        topic,
        payload,
        delaySeconds: options.delaySeconds,
        runAt: options.runAt,
        key: options.key,
        idempotencyKey: options.idempotencyKey,
      },
      options.idempotencyKey,
    );
    return res.sendEventLater;
  },

  async cancel(
    id: string,
    options: EventCancelOptions = {},
  ): Promise<EventCancelResult> {
    if (!id) {
      throw new AidashError("event id is required", { code: "INVALID" });
    }
    const client = getClient();
    const res = await client.graphql<{ cancelEvent: EventCancelResult }>(
      `mutation CancelEvent(
        $node: String,
        $id: ID!,
        $idempotencyKey: String
      ) {
        cancelEvent(
          node: $node,
          id: $id,
          idempotencyKey: $idempotencyKey
        ) {
          id
          cancelled
        }
      }`,
      {
        node: client.resolveNode(options.node, false),
        id,
        idempotencyKey: options.idempotencyKey,
      },
      options.idempotencyKey,
    );
    return res.cancelEvent;
  },
};

/** Invoke pinned registered Script tools. */
export const tools = {
  async call(
    ref: string,
    input: unknown,
    idempotencyKey?: string,
  ): Promise<unknown> {
    if (!ref) {
      throw new AidashError("tool ref is required (e.g. name@version)", {
        code: "INVALID",
      });
    }
    const client = getClient();
    const res = await client.graphql<{ callTool: Record<string, unknown> }>(
      `mutation CallTool(
        $ref: String!,
        $input: JSON!,
        $idempotencyKey: String
      ) {
        callTool(
          ref: $ref,
          input: $input,
          idempotencyKey: $idempotencyKey
        ) {
          output
          version
          invocationId
        }
      }`,
      { ref, input, idempotencyKey },
      idempotencyKey,
    );
    const result = res.callTool;
    return result && typeof result === "object" && "output" in result
      ? result.output
      : result;
  },
};

/** Single-shot catalog-approved model invocation with deterministic mock support. */
export const model = {
  async generate(
    modelName: string,
    input: unknown,
    schema?: JsonSchema,
    idempotencyKey?: string,
  ): Promise<unknown> {
    if (!modelName) {
      throw new AidashError(
        "model name is required (there is no default model)",
        { code: "INVALID" },
      );
    }
    const mock = tryConsumeMockModel(modelName);
    if (mock.mocked) {
      if (schema !== undefined) {
        validateJsonSchema(mock.value, schema);
      }
      return mock.value;
    }
    const client = getClient();
    const res = await client.graphql<{
      generateModel: Record<string, unknown>;
    }>(
      `mutation GenerateModel(
        $model: String!,
        $input: JSON!,
        $schema: JSON,
        $idempotencyKey: String
      ) {
        generateModel(
          model: $model,
          input: $input,
          schema: $schema,
          idempotencyKey: $idempotencyKey
        ) {
          output
          model
          callId
        }
      }`,
      { model: modelName, input, schema, idempotencyKey },
      idempotencyKey,
    );
    const result = res.generateModel;
    const output =
      result && typeof result === "object" && "output" in result
        ? result.output
        : result;
    if (schema !== undefined) {
      validateJsonSchema(output, schema);
    }
    return output;
  },
};

function validateAgentTarget(options: AgentCallOptions): void {
  const hasAgent = options.agent !== undefined;
  const hasPolicy = options.policy !== undefined;
  if (hasAgent === hasPolicy) {
    throw new AidashError("specify either agent or policy, not both", {
      code: "INVALID",
    });
  }
  if (hasPolicy && options.draft === undefined) {
    throw new AidashError(
      "draft is required when running a Generated Agent via policy",
      { code: "INVALID" },
    );
  }
  if (hasAgent && options.draft !== undefined) {
    throw new AidashError("draft is only valid with policy, not with agent", {
      code: "INVALID",
    });
  }
}

/** Run or start approved Registry Agents and Generated Agents. */
export const agent = {
  async run(options: AgentCallOptions): Promise<AgentRunResult> {
    validateAgentTarget(options);
    const client = getClient();
    const res = await client.graphql<{ runAgent: AgentRunResult }>(
      `mutation RunAgent(
        $agent: String,
        $policy: String,
        $draft: JSON,
        $input: JSON,
        $schema: JSON,
        $node: String,
        $idempotencyKey: String
      ) {
        runAgent(
          agent: $agent,
          policy: $policy,
          draft: $draft,
          input: $input,
          schema: $schema,
          node: $node,
          idempotencyKey: $idempotencyKey
        ) {
          runId
          output
          status
        }
      }`,
      {
        agent: options.agent,
        policy: options.policy,
        draft: options.draft,
        input: options.input,
        schema: options.schema,
        node: client.resolveNode(options.node, false),
        idempotencyKey: options.idempotencyKey,
      },
      options.idempotencyKey,
    );
    if (
      options.schema !== undefined &&
      res.runAgent &&
      "output" in res.runAgent
    ) {
      validateJsonSchema(res.runAgent.output, options.schema);
    }
    return res.runAgent;
  },

  async start(options: AgentStartOptions): Promise<AgentStartResult> {
    validateAgentTarget(options);
    if (!options.key) {
      throw new AidashError("key is required for agent.start", {
        code: "INVALID",
      });
    }
    const client = getClient();
    const res = await client.graphql<{ startAgent: AgentStartResult }>(
      `mutation StartAgent(
        $agent: String,
        $policy: String,
        $draft: JSON,
        $key: String!,
        $input: JSON,
        $schema: JSON,
        $node: String,
        $idempotencyKey: String
      ) {
        startAgent(
          agent: $agent,
          policy: $policy,
          draft: $draft,
          key: $key,
          input: $input,
          schema: $schema,
          node: $node,
          idempotencyKey: $idempotencyKey
        ) {
          runId
          key
          status
        }
      }`,
      {
        agent: options.agent,
        policy: options.policy,
        draft: options.draft,
        key: options.key,
        input: options.input,
        schema: options.schema,
        node: client.resolveNode(options.node, false),
        idempotencyKey: options.idempotencyKey,
      },
      options.idempotencyKey,
    );
    return res.startAgent;
  },
};

/** Send a notice to the acting person's bell (`notify` Declared Effect). */
export async function notify(
  title: string,
  body: string,
  link?: string,
): Promise<NotifyResult> {
  if (!title) {
    throw new AidashError("title is required", { code: "INVALID" });
  }
  const client = getClient();
  const res = await client.graphql<{ notify: NotifyResult }>(
    `mutation Notify($title: String!, $body: String!, $link: String) {
      notify(title: $title, body: $body, link: $link) {
        id
        createdAt
      }
    }`,
    { title, body, link },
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
  level: "debug" | "info" | "warn" | "error",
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

/** Structured JSON logs written to stderr (stdout stays pure JSON). */
export const log = {
  debug: (message: string, fields?: Record<string, unknown>) =>
    emitLog("debug", message, fields),
  info: (message: string, fields?: Record<string, unknown>) =>
    emitLog("info", message, fields),
  warn: (message: string, fields?: Record<string, unknown>) =>
    emitLog("warn", message, fields),
  error: (message: string, fields?: Record<string, unknown>) =>
    emitLog("error", message, fields),
};
