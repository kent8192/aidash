# Script SDK for Python (`aidash`)

The `aidash` Python package is preinstalled in Execution Pods and App Pods. It uses only the Python standard library and acts as a thin client over the App API (`http://api.aidash.internal/` through the Egress gateway in Execution Pods, or using the Viewer Token in App Pods). Scripts hold no secret.

For live reference inside a Pod, run `aidash help <topic>` or call `aidash.help("topic")` (`data`, `records`, `events`, `tools`, `model`, `agent`, `notify`, `me`, `log`, `effects`, `examples`).

## Where it works

`aidash` works in registered Script tools, inline Routers and Watchers, App Servers, and drafts under test. Code written ad hoc outside those contexts cannot call the App API.

## Environment variables

- `AIDASH_API_URL` — Base URL (defaults to `http://api.aidash.internal/`).
- `AIDASH_APP_TOKEN` — Optional bearer token (supplied automatically when scoped).
- `AIDASH_NODE` — Default Node name used when `node=` is omitted.
- `AIDASH_SDK_MOCK_MODELS` — JSON array or `{model: [...]}` map enabling deterministic offline mocking of `aidash.model.generate`.
- `AIDASH_SDK_MOCK_STATE_FILE` — Optional file path persisting mock queue cursor across subprocess invocations.

## Identity, logging, and notifications

```python
import aidash

identity = aidash.me()  # {"tenant": "...", "subject": "..."}
aidash.log.info("processing batch", count=3)  # JSON line written to stderr
aidash.notify("Run finished", "Summary is ready.", link="/nodes/main/apps/reports")
```

- `aidash.me(*, client=None)` — Returns the acting Tenant and subject.
- `aidash.log.{debug,info,warn,error}(message, **fields)` — Emits structured JSON to **stderr** so stdout stays pure JSON.
- `aidash.log.write(level, message, *, fields=None, client=None)` — Records a line in the log of the running Script tool call via GraphQL `writeLog(input: WriteLogInput!)` returning `{recorded, timestamp}`. `level` is `debug`, `info`, `warn`, or `error`; `message` is 1..=8192 UTF-8 bytes without NUL, and `fields` at most 8 KiB of JSON. One call keeps 1,000 lines or 1 MiB; after that `recorded` is `false`.
- `aidash.notify(title, body, link=None, *, idempotency_key=None, client=None)` — Sends a notice to the acting person's bell. There is no recipient parameter. A repeat with the same key sends nothing; the key belongs to the person and the Duty. Requires Declared Effect `notify`.

## `aidash.data`

`aidash.data.records` accesses versioned Collection Records (`records:read` / `records:write`):

- `query(collection=None, *, node=None, collection_id=None, filter=None, sort=None, limit=None, offset=None, include_deleted=False, include_references=None, client=None)`
- `get(collection, record_id, *, node=None, collection_id=None, include_deleted=False, client=None)`
- `versions(collection, record_id, *, node=None, collection_id=None, limit=None, offset=None, client=None)`
- `aggregate(collection, aggregates, *, node=None, collection_id=None, filter=None, group_by=None, client=None)`
- `insert(collection, data, *, node=None, collection_id=None, evidence=None, idempotency_key=None, client=None)`
- `update(collection, record_id, expected_version, patch, *, node=None, collection_id=None, evidence=None, idempotency_key=None, client=None)` — Uses RFC 7396 JSON Merge Patch.
- `delete(collection, record_id, expected_version, *, node=None, collection_id=None, evidence=None, idempotency_key=None, client=None)` — Soft delete (90-day restore window).
- `restore(collection, record_id, *, node=None, collection_id=None, evidence=None, idempotency_key=None, client=None)`
- `batch(collection, operations, *, node=None, collection_id=None, idempotency_key=None, client=None)` — Atomic multi-operation write.

Pass `idempotency_key` to a Record write that may be repeated. Under the same key the write happens once, and a repeat returns the first result. A key belongs to its caller, operation and Collection. Another write under the same key is refused, and so is a repeat whose result retention has pruned.

Pass either `collection` (name) or `collection_id` (UUID), never both. Query filters, sorts, `group_by`, and aggregates (except `isnull`, `isnotnull`, and row `count`) use explicit caller types: `text`, `number`, `integer`, `boolean`, or `datetime` (RFC 3339).

The 8 read-only Aidash data kinds sit beside `records` under `aidash.data`:

- `tasks(...)`, `runs(...)`, `duties(...)`, `decisions(...)`, `spend(...)` — All accept `*, node=None, filter=None, sort=None, limit=None, offset=None, selection=<default>, client=None`. `tasks` also accepts `coverage="COMPLETE"`: every Task of the Tenant or a refusal (`script-tools.md`).
- `drive(...)` — Accepts `*, node=None, version=None, filter=None, sort=None, limit=None, offset=None, selection=<default>, client=None`.
- `people(*, node=None, selection=<default>, client=None)` — Reads member display info and approved Agents (effect: `aidash:people`; does not accept `filter`, `limit`, or `offset`).
- `drive_content(path, *, node=None, version=None, dest=None, client=None)` — Streams raw bytes from `GET /api/app/drive/content` (requires `path` and resolved `node`; optional non-negative integer `version`; effect: `aidash:drive`). Pass `dest` to stream directly to disk for files larger than 16 MiB.
- `settings(*, node=None, selection=<default>, client=None)` — Allowlisted viewer, Tenant, and Node settings (`viewer`, `tenant`, `nodes`, `budgets`; effect: `aidash:settings`).

Each kind requires its matching `aidash:<kind>` Declared Effect. None of them can write Aidash data.

## `aidash.events`

- `aidash.events.send(topic, payload, *, node=None, key=None, idempotency_key=None, client=None)` — Emits an event immediately via GraphQL `emitEvent(node, topic, payload, key, idempotencyKey, deliverAt)`. `key` names what the event is about and may repeat; `idempotency_key` makes a repeated call send nothing twice. Returns `{eventId, delayed, deliverAt, receivers}`.
- `aidash.events.send_later(topic, payload, *, delay_seconds=None, deliver_at=None, node=None, key, idempotency_key=None, client=None)` — Schedules a Delayed Event via GraphQL `emitEvent(deliverAt: ...)`. Requires a non-empty `key` and exactly one of `delay_seconds` (non-negative int converted to UTC RFC 3339) or RFC 3339 `deliver_at`. Returns `{eventId, delayed, deliverAt, receivers}`.
- `aidash.events.cancel(topic, key, *, node=None, client=None)` — Cancels a previously scheduled delayed event via GraphQL `cancelEvent(node, topic, key)`. Returns `{cancelled}`.

## `aidash.tools`

- `aidash.tools.get(id, version, *, node=None, client=None)` — Reads metadata for a registered Script tool via GraphQL `scriptTool(node, id, version)`. Returns `{id, version, language, replay, declaredEffects, pure, inputSchema, outputSchema, image, bundledApp, dependencies, tests}`.
- `aidash.tools.call(ref, input, idempotency_key=None, *, node=None, client=None)` — Runs a registered Script tool pinned to an exact version (e.g. `normalize-invoice@1.2.0`) via GraphQL `callScriptTool(node, toolRef, input, idempotencyKey)`, waits up to 600 s, and returns its `output`. When the call did not succeed it raises `AidashError` with `.code` `SCRIPT_TOOL_FAILED`, `SCRIPT_TOOL_CANCELLED`, `SCRIPT_TOOL_UNCERTAIN`, or `SCRIPT_TOOL_RUNNING` (not ended yet), and the whole record `{invocationId, tool, status, deduplicated, replay, imageDigest, output, error, logs}` in `.details`. A tool that already runs above this call is refused as a cycle.

## `aidash.model`

- `aidash.model.generate(model, input, schema=None, idempotency_key=None, *, node=None, instructions=None, max_output_tokens=None, retry_key=None, client=None)` — Single-shot question to a catalog-approved model via GraphQL `generateWithModel(input: GenerateWithModelInput!)` (no default model, no tools, no history, no Task started). `GenerateWithModelInput` fields are `{node, model, instructions?, input, schema?, maxOutputTokens?, retryKey?}`; `retry_key` defaults to `idempotency_key` when omitted. Server response fields are `{modelCallId, model, text, structuredOutput, inputTokens, outputTokens}`. Returns `structuredOutput` (validated against `schema`) when `schema` is provided, or `text` otherwise.

### Offline mocking in example tests

Set `AIDASH_SDK_MOCK_MODELS` to either a JSON array of responses consumed FIFO or an object mapping each model name to a FIFO array:

```json
{ "model-a": [{ "output": { "category": "billing" } }, { "text": "fallback" }] }
```

Envelope objects may use `output`, `response`, `text`, or `error` (and optional `model` to verify the requested model name). Raw JSON values are also accepted directly. Mocked calls perform zero network access and cost nothing.

## `aidash.agent`

- `aidash.agent.run(agent=None, *, policy_id=None, reason=None, draft=None, title, prompt, output_schema=None, thread_id=None, node=None, idempotency_key=None, timeout_secs=None, client=None)` — Runs an approved Registry Agent or a Generated Agent (`policy_id`, optional `reason` and `draft`) via GraphQL `runAgent(input: ScriptAgentCallInput!, timeoutSecs)` and waits for the answer, 600 s at most. If the wait or the script ends first, the Agent stops.
- `aidash.agent.start(agent=None, *, event_key, policy_id=None, reason=None, draft=None, title, prompt, output_schema=None, thread_id=None, node=None, idempotency_key=None, client=None)` — Starts an Agent Run asynchronously via GraphQL `startAgent(input: ScriptAgentCallInput!)`; completion emits `agent.completed` under `event_key`.

Both return `{taskId, runId, status, eventTopic, eventKey, output, outputText, topologyParticipantAdded}`. Specify exactly one of `agent` or `policy_id`; `reason` and `draft` are only valid with `policy_id`. `title` and `prompt` are required; `event_key` is required for `start`. Requires Declared Effect `agent:<name|policy>`. A Generation Policy that requires human approval is refused. The child Run lives under the Script tool call and never becomes a Topology Participant. If `output_schema` is given, the Agent's Task repeats until its final answer conforms (bounded by Budget).

## Errors and client customization

- `AidashError` — Base error with `.code`, `.details`, and `.status`.
- `GraphQLError` — Subclass raised when `/api/app` returns GraphQL errors (`.errors`).
- `SchemaValidationError` — Subclass raised when JSON Schema validation fails (`.path`).
- `AppClient(api_url=..., token=..., node=..., proxy_url=..., timeout=...)` and `get_client()` — Available if you need an explicit client instance.
