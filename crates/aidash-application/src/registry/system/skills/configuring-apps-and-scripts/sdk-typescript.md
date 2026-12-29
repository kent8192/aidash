# Script SDK for TypeScript / Deno (`aidash`)

TypeScript Script tools run under Deno with the preinstalled `aidash` module mapped via `import_map.json` (`"aidash": "./aidash/mod.ts"`). The module reads environment variables lazily inside each call, so a `pure` Script tool can import from `"aidash"` and run with **zero Deno permissions** (no `--allow-*` flags).

For live reference inside a Pod, run `aidash help <topic>` or call `help("topic")` (`data`, `records`, `events`, `tools`, `model`, `agent`, `notify`, `me`, `log`, `effects`, `examples`).

## Exports from `"aidash"`

- Namespaces: `data`, `records`, `events`, `tools`, `model`, `agent`, `log`
- Functions: `me`, `notify`, `help`, `getClient`, `validateJsonSchema`
- Classes & constants: `AppClient`, `DEFAULT_API_URL`, `HELP_TOPICS`, `AidashError`, `GraphQLError`, `SchemaValidationError`
- Types: exported via `export type * from "./types.ts"` (`JsonValue`, `JsonObject`, `JsonSchema`, `FieldValueType`, `SortDirection`, `AggregateOp`, `ChangeKind`, `SortSpec`, `GroupBySpec`, `AggregateSpec`, `EvidenceRef`, `RecordObject`, `RecordPage`, `WriteProvenance`, `RecordVersion`, `AggregateRow`, `RecordWriteResult`, `BatchOpOutcome`, `MeInfo`, `NotifyResult`, `EventEmitResult`, `EventCancelResult`, `ScriptToolInfo`, `ScriptCallResult`, `GenerateWithModelResult`, `ScriptAgentResult`, `WriteLogResult`, `LogLevel`, and option types).

## Identity, logging, and notifications

```ts
import { log, me, notify } from "aidash";

const identity = await me(); // { tenant, subject }
log.info("started", { subject: identity.subject }); // JSON line on stderr
await notify(
  "Build report ready",
  "Open the report to review.",
  "/nodes/main/apps/reports",
);
```

- `me(): Promise<MeInfo>` — Returns `{ tenant, subject }`.
- `log.{debug,info,warn,error}(message: string, fields?: Record<string, unknown>): void` — Writes structured JSON lines to **stderr** so stdout stays pure JSON.
- `log.write(level: LogLevel, message: string, { fields? }?): Promise<WriteLogResult>` — Records a line in the log of the running Script tool call via GraphQL `writeLog(input: WriteLogInput!)` returning `{ recorded, timestamp }`. `fields` is at most 8 KiB of JSON. One call keeps 1,000 lines or 1 MiB; after that `recorded` is `false`.
- `notify(title: string, body: string, link?: string, options?: { idempotencyKey?: string }): Promise<NotifyResult>` — Notifies the acting person's bell (effect: `notify`). No recipient parameter exists. A repeat with the same key sends nothing; the key belongs to the person and the Duty.

## `data`

`data.records` (also re-exported as top-level `records`) manages versioned Collection Records (`records:read` / `records:write`):

- `data.records.query(collection?, { node?, collectionId?, filter?, sort?, limit?, offset?, includeDeleted?, includeReferences? }): Promise<RecordPage>`
- `data.records.get(collection, id, { node?, collectionId?, includeDeleted? }): Promise<RecordObject | null>`
- `data.records.versions(collection, recordId, { node?, collectionId?, limit?, offset? }): Promise<RecordVersion[]>`
- `data.records.aggregate(collection, aggregates, { node?, collectionId?, filter?, groupBy? }): Promise<AggregateRow[]>`
- `data.records.insert(collection, recordData, { node?, collectionId?, evidence?, idempotencyKey? }): Promise<RecordWriteResult>`
- `data.records.update(collection, id, expectedVersion, patch, { node?, collectionId?, evidence?, idempotencyKey? }): Promise<RecordWriteResult>` — RFC 7396 JSON Merge Patch.
- `data.records.delete(collection, id, expectedVersion, { node?, collectionId?, evidence?, idempotencyKey? }): Promise<RecordWriteResult>`
- `data.records.restore(collection, id, { node?, collectionId?, evidence?, idempotencyKey? }): Promise<RecordWriteResult>`
- `data.records.batch(collection, operations, { node?, collectionId?, idempotencyKey? }): Promise<BatchOpOutcome[]>`

Pass `idempotencyKey` to a Record write that may be repeated. Under the same key the write happens once, and a repeat returns the first result. A key belongs to its caller, operation and Collection. Another write under the same key is refused, and so is a repeat whose result retention has pruned.

Pass either `collection` or `collectionId`, never both. Explicit type literals in `SortSpec`, `GroupBySpec`, and `AggregateSpec` are `"TEXT" | "NUMBER" | "INTEGER" | "BOOLEAN" | "DATETIME"`.

The 8 read-only Aidash data kinds sit beside `records` under `data`:

- `data.tasks(options?)`, `data.runs(options?)`, `data.duties(options?)`, `data.decisions(options?)`, `data.spend(options?)` — Accept `{ node?, filter?, sort?, limit?, offset?, selection? }`. `data.tasks` also accepts `coverage: "COMPLETE"`: every Task of the Tenant or a refusal (`script-tools.md`).
- `data.drive(options?)` — Accepts `{ node?, version?, filter?, sort?, limit?, offset?, selection? }`.
- `data.people({ node?, selection? }?)` — Reads member display info and approved Agents (effect: `aidash:people`).
- `data.driveContent(path, { node?, version? }?): Promise<Uint8Array>` — Fetches bytes from `/api/app/drive/content` (requires `path` and resolved `node`; optional non-negative integer `version`; effect: `aidash:drive`).
- `data.driveContentStream(path, { node?, version? }?): Promise<ReadableStream<Uint8Array>>` — Streams Drive bytes without buffering > 16 MiB in memory (requires `path` and resolved `node`; optional non-negative integer `version`; effect: `aidash:drive`).
- `data.settings({ node?, selection? }?)` — Allowlisted viewer, Tenant, and Node settings (effect: `aidash:settings`).

## `events`

- `events.send(topic, payload, { node?, key?, idempotencyKey? }): Promise<EventEmitResult>` — Calls GraphQL `emitEvent(node, topic, payload, key, idempotencyKey, deliverAt)` returning `{ eventId, delayed, deliverAt, receivers }`. `key` names what the event is about and may repeat; `idempotencyKey` makes a repeated call send nothing twice.
- `events.sendLater(topic, payload, { key, delaySeconds? | deliverAt?, node?, idempotencyKey? }): Promise<EventEmitResult>` — Requires non-empty `key` and exactly one of `delaySeconds` or RFC 3339 `deliverAt`.
- `events.cancel(topic, key, { node? }): Promise<EventCancelResult>` — Calls GraphQL `cancelEvent(node, topic, key)` returning `{ cancelled }`.

## `tools`

- `tools.get(id, version, { node? }?): Promise<ScriptToolInfo>` — Calls GraphQL `scriptTool(node, id, version)` returning `{ id, version, language, replay, declaredEffects, pure, inputSchema, outputSchema, image, bundledApp, dependencies, tests }`.
- `tools.call(ref, input, idempotencyKey?, { node? }?): Promise<unknown>` — Always pin an exact version ref such as `"normalize-invoice@1.2.0"`. Runs the tool via GraphQL `callScriptTool(node, toolRef, input, idempotencyKey)`, waits up to 600 s, and returns its `output`. When the call did not succeed it throws `AidashError` with `code` `SCRIPT_TOOL_FAILED`, `SCRIPT_TOOL_CANCELLED`, `SCRIPT_TOOL_UNCERTAIN`, or `SCRIPT_TOOL_RUNNING` (not ended yet), and the whole `ScriptCallResult` in `details`. A tool that already runs above this call is refused as a cycle.

## `model`

- `model.generate(modelName, input, schema?, idempotencyKey?, { node?, instructions?, maxOutputTokens?, retryKey? }?): Promise<unknown>` — Single-shot call to a catalog-approved model via GraphQL `generateWithModel(input: GenerateWithModelInput!)` (effect: `model:<name>`, no default model). `retryKey` defaults to `idempotencyKey`. Returns `structuredOutput` (validated against `schema`) when `schema` is supplied, or `text` otherwise.
- When `AIDASH_SDK_MOCK_MODELS` is set (JSON array or `{ [model]: [...] }` map, optional envelope keys `model`, `output`, `response`, `text`, `error`), responses are consumed FIFO with zero network access and validated against `schema`.

## `agent`

- `agent.run({ agent | policyId, reason?, draft?, title, prompt, outputSchema?, threadId?, node?, idempotencyKey?, timeoutSecs? }): Promise<ScriptAgentResult>` — Calls GraphQL `runAgent(input: ScriptAgentCallInput!, timeoutSecs)` and waits for the answer, 600 s at most. If the wait or the script ends first, the Agent stops.
- `agent.start({ eventKey, agent | policyId, reason?, draft?, title, prompt, outputSchema?, threadId?, node?, idempotencyKey? }): Promise<ScriptAgentResult>` — Calls GraphQL `startAgent(input: ScriptAgentCallInput!)`; completion emits `agent.completed` under `eventKey`.

Both return `{ taskId, runId, status, eventTopic, eventKey, output, outputText, topologyParticipantAdded }`. Specify exactly one of `agent` or `policyId` (`reason` and `draft` are only valid with `policyId`). Requires Declared Effect `agent:<name|policy>`. Human-approval Generation Policies are refused.

## Environment variables

- `AIDASH_API_URL` (defaults to `http://api.aidash.internal/`)
- `AIDASH_APP_TOKEN`
- `AIDASH_NODE`
- `AIDASH_SDK_MOCK_MODELS`
