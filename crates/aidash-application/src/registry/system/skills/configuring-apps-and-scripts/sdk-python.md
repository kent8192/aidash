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
- `aidash.notify(title, body, link=None, *, client=None)` — Sends a notice to the acting person's bell. There is no recipient parameter. Requires Declared Effect `notify`.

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

Pass either `collection` (name) or `collection_id` (UUID), never both. Query filters, sorts, `group_by`, and aggregates (except `isnull`, `isnotnull`, and row `count`) use explicit caller types: `text`, `number`, `integer`, `boolean`, or `datetime` (RFC 3339).

The 8 read-only Aidash data kinds sit beside `records` under `aidash.data`:

- `tasks(...)`, `runs(...)`, `drive(...)`, `people(...)`, `duties(...)`, `decisions(...)`, `spend(...)` — All accept `*, node=None, filter=None, limit=None, offset=None, selection="items total limit offset", client=None`.
- `drive_content(version_id, *, node=None, dest=None, client=None)` — Streams raw bytes from `GET /api/app/drive/content` (effect: `aidash:drive`). Pass `dest` to stream directly to disk for files larger than 16 MiB.
- `settings(*, node=None, selection="data", client=None)` — Allowlisted viewer, Tenant, and Node settings (effect: `aidash:settings`).

Each kind requires its matching `aidash:<kind>` Declared Effect. None of them can write Aidash data.

## `aidash.events`

- `aidash.events.send(topic, payload, *, node=None, key=None, idempotency_key=None, client=None)` — Emits an event immediately.
- `aidash.events.send_later(topic, payload, *, delay_seconds=None, run_at=None, node=None, key=None, idempotency_key=None, client=None)` — Schedules a Delayed Event; specify exactly one of `delay_seconds` (non-negative int) or ISO-8601 `run_at`.
- `aidash.events.cancel(event_id, *, node=None, idempotency_key=None, client=None)` — Cancels a previously scheduled event by ID.

## `aidash.tools`

- `aidash.tools.call(ref, input, idempotency_key=None, *, client=None)` — Calls a registered Script tool pinned to an exact version, e.g. `normalize-invoice@1.2.0`. Returns the tool's `output` field.

## `aidash.model`

- `aidash.model.generate(model, input, schema=None, idempotency_key=None, *, client=None)` — Single-shot question to a catalog-approved model (no default model, no tools, no history, no Task started). Requires Declared Effect `model:<name>`. Recorded in `model_calls`, charged to the caller's Budget, and checked by Data Protection. When `schema` (JSON Schema) is provided, the output is validated against it.

### Offline mocking in example tests

Set `AIDASH_SDK_MOCK_MODELS` to either a JSON array of responses consumed FIFO or an object mapping each model name to a FIFO array:

```json
{ "model-a": [{ "output": { "category": "billing" } }, { "text": "fallback" }] }
```

Envelope objects may use `output`, `response`, `text`, or `error` (and optional `model` to verify the requested model name). Raw JSON values are also accepted directly. Mocked calls perform zero network access and cost nothing.

## `aidash.agent`

- `aidash.agent.run(agent=None, *, policy=None, draft=None, input=None, schema=None, node=None, idempotency_key=None, client=None)` — Runs an approved Registry Agent or a Generated Agent (`policy` + `draft`) and waits for the result. If the script stops, the child Run stops.
- `aidash.agent.start(agent=None, *, key, policy=None, draft=None, input=None, schema=None, node=None, idempotency_key=None, client=None)` — Starts an Agent Run asynchronously; completion emits `agent.completed` under `key`.

Specify exactly one of `agent` or `policy`; `draft` is required with `policy` and rejected with `agent`. Requires Declared Effect `agent:<name|policy>`. A Generation Policy that requires human approval is refused. The child Run lives under the Script tool call and never becomes a Topology Participant. If `schema` is given, the Agent's Task repeats until its final answer conforms (bounded by Budget).

## Errors and client customization

- `AidashError` — Base error with `.code`, `.details`, and `.status`.
- `GraphQLError` — Subclass raised when `/api/app` returns GraphQL errors (`.errors`).
- `SchemaValidationError` — Subclass raised when JSON Schema validation fails (`.path`).
- `AppClient(api_url=..., token=..., node=..., proxy_url=..., timeout=...)` and `get_client()` — Available if you need an explicit client instance.
