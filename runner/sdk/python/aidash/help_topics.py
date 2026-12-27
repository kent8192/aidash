"""Built-in reference topics for `aidash help [topic]` (#1657 decision 27)."""

from __future__ import annotations

TOPICS: dict[str, str] = {
    "data": """aidash data — Records plus 8 read-only Aidash data kinds (#1866)

Sub-namespaces:
  aidash.data.records        Versioned Collection Records (read/write)
  aidash.data.tasks          Tasks and Cards (read-only, effect: aidash:tasks)
  aidash.data.runs           Runs, timings, cost, output refs (effect: aidash:runs)
  aidash.data.drive          Drive files and version metadata (effect: aidash:drive)
  aidash.data.drive_content  Stream Drive bytes via /api/app/drive/content (effect: aidash:drive)
  aidash.data.people         Members and approved Agents, no email (effect: aidash:people)
  aidash.data.duties         Duty definitions and firings, no payloads (effect: aidash:duties)
  aidash.data.decisions      Viewer's pending decisions, no question text (effect: aidash:decisions)
  aidash.data.spend          Spend and Budget use in view (effect: aidash:spend)
  aidash.data.settings       Allowlisted viewer/Tenant/Node settings (effect: aidash:settings)

CLI:
  aidash data <tasks|runs|duties|decisions|spend> [--node NODE] [--filter JSON] [--sort JSON] [--limit N] [--offset N] [--selection GQL]
  aidash data tasks --coverage COMPLETE   every Task of the Tenant or a refusal (no --node, --filter or --sort)
  aidash data drive [--node NODE] [--version N] [--filter JSON] [--sort JSON] [--limit N] [--offset N] [--selection GQL]
  aidash data <people|settings> [--node NODE] [--selection GQL]
  aidash data drive-content --path PATH [--node NODE] [--version N] [--out PATH]
""",
    "records": """aidash data records — Versioned Collection Records (#1655)

Effects: records:read (query/get/versions/aggregate), records:write (insert/update/delete/restore/batch)

Python:
  aidash.data.records.query(collection, node=..., filter=..., sort=..., limit=..., offset=..., include_deleted=False, include_references=...)
  aidash.data.records.get(collection, record_id, node=..., include_deleted=False)
  aidash.data.records.versions(collection, record_id, node=..., limit=..., offset=...)
  aidash.data.records.aggregate(collection, aggregates, node=..., filter=..., group_by=...)
  aidash.data.records.insert(collection, data, node=..., evidence=..., idempotency_key=...)
  aidash.data.records.update(collection, record_id, expected_version, patch, node=..., evidence=..., idempotency_key=...)
  aidash.data.records.delete(collection, record_id, expected_version, node=..., evidence=..., idempotency_key=...)
  aidash.data.records.restore(collection, record_id, node=..., evidence=..., idempotency_key=...)
  aidash.data.records.batch(collection, operations, node=..., idempotency_key=...)

CLI:
  aidash data records query --collection NAME --node NODE [--filter JSON] [--sort JSON] [--limit N] [--offset N]
  aidash data records get --collection NAME --id UUID --node NODE
  aidash data records versions --collection NAME --id UUID --node NODE
  aidash data records aggregate --collection NAME --aggregates JSON --node NODE [--filter JSON] [--group-by JSON]
  aidash data records insert --collection NAME --data JSON --node NODE [--idempotency-key KEY]
  aidash data records update --collection NAME --id UUID --expected-version N --patch JSON --node NODE [--idempotency-key KEY]
  aidash data records delete --collection NAME --id UUID --expected-version N --node NODE [--idempotency-key KEY]
  aidash data records restore --collection NAME --id UUID --node NODE [--idempotency-key KEY]
  aidash data records batch --collection NAME --operations JSON --node NODE [--idempotency-key KEY]

Repeat a write with the same idempotency key and it happens once: the answer is the first result. Another write under that key is refused.
Updates use RFC 7396 Merge Patch. Specify either --collection or --collection-id.
""",
    "events": """aidash events — Send, schedule, and cancel events (#1656, #1657)

Effect: events:emit

Python:
  aidash.events.send(topic, payload, *, node=None, key=None, idempotency_key=None)
  aidash.events.send_later(topic, payload, *, delay_seconds=... | deliver_at=..., node=None, key=..., idempotency_key=None)
  aidash.events.cancel(topic, key, *, node=None)

CLI:
  aidash events send --topic TOPIC --payload JSON [--node NODE] [--key KEY] [--idempotency-key KEY]
  aidash events send-later --topic TOPIC --payload JSON --key KEY (--delay-seconds N | --deliver-at RFC3339) [--node NODE] [--idempotency-key KEY]
  aidash events cancel --topic TOPIC --key KEY [--node NODE]
""",
    "tools": """aidash tools — Inspect and call pinned registered Script tools (#1657)

Always pin an exact version ref, for example `normalize-invoice@1.2.0`.

Python:
  aidash.tools.get(id, version, *, node=None)
  aidash.tools.call(ref, input, idempotency_key=None, *, node=None)

CLI:
  aidash tools get --id ID --version VERSION [--node NODE]
  aidash tools call --ref normalize-invoice@1.2.0 --input '{"raw":"inv 42"}' [--node NODE] [--idempotency-key KEY]
""",
    "model": """aidash model — Single-shot catalog-approved model call (#1657)

Declared Effect: model:<name> (no default model).
No tools, no history, no Task started. Optional JSON Schema enforces output shape.
When AIDASH_SDK_MOCK_MODELS is set, responses are consumed FIFO with zero network access.

Python:
  aidash.model.generate(model, input, schema=None, idempotency_key=None, *, node=None, instructions=None, max_output_tokens=None, retry_key=None)

CLI:
  aidash model generate --model NAME --input TEXT_OR_JSON [--node NODE] [--instructions TEXT] [--schema JSON] [--max-output-tokens N] [--retry-key KEY] [--idempotency-key KEY]
""",
    "agent": """aidash agent — Run or start approved Registry / Generated Agents (#1657)

Declared Effect: agent:<name|policy>
A Generation Policy requiring human approval is refused.
Called Runs live under the Script tool call without becoming a Topology Participant.

Python:
  aidash.agent.run(agent=..., *, title=..., prompt=..., output_schema=..., thread_id=..., node=..., idempotency_key=..., timeout_secs=...)
  aidash.agent.run(*, policy_id=..., reason=..., draft=..., title=..., prompt=..., output_schema=..., thread_id=..., node=..., idempotency_key=..., timeout_secs=...)
  aidash.agent.start(agent=..., *, event_key=..., title=..., prompt=..., output_schema=..., thread_id=..., node=..., idempotency_key=...)

CLI:
  aidash agent run (--agent REF | --policy-id NAME [--reason TEXT] [--draft JSON]) --title TEXT --prompt TEXT [--output-schema JSON] [--thread-id UUID] [--node NODE] [--idempotency-key KEY] [--timeout-secs N]
  aidash agent start --event-key KEY (--agent REF | --policy-id NAME [--reason TEXT] [--draft JSON]) --title TEXT --prompt TEXT [--output-schema JSON] [--thread-id UUID] [--node NODE] [--idempotency-key KEY]
""",
    "notify": """aidash notify — Notify the person this script acts for (#1866)

Declared Effect: notify
There is no recipient parameter; notifications always go to the acting person's bell.

Python:
  aidash.notify(title, body, link=None, *, idempotency_key=None)

CLI:
  aidash notify --title TEXT --body TEXT [--link URL] [--idempotency-key KEY]
""",
    "me": """aidash me — Inspect acting Tenant and subject

Python:
  aidash.me()

CLI:
  aidash me
""",
    "log": """aidash log — Structured JSON logs to stderr or GraphQL writeLog

Python:
  aidash.log.debug(message, **fields)
  aidash.log.info(message, **fields)
  aidash.log.warn(message, **fields)
  aidash.log.error(message, **fields)
  aidash.log.write(level, message, *, fields=None)

CLI:
  aidash log <debug|info|warn|error> MESSAGE [--data JSON]
  aidash log write <debug|info|warn|error> MESSAGE [--data JSON]
""",
    "effects": """Declared Effects (unified vocabulary for Script tools and apps, #1657 & #1866)

  (empty list)          pure — no network or external access; Deno runs with zero --allow-* flags
  records:read          Read Collection Records
  records:write         Write Collection Records
  aidash:tasks          Read Tasks and Cards
  aidash:runs           Read Runs, timings, costs, output refs
  aidash:drive          Read Drive metadata and stream content
  aidash:people         Read members (no email) and approved Agents
  aidash:duties         Read Duty definitions and firings (no payloads)
  aidash:decisions      Read acting viewer's pending decisions (no question text)
  aidash:spend          Read spend and Budget usage in view
  aidash:settings       Read allowlisted viewer/Tenant/Node settings
  notify                Send notice to the acting person's bell
  events:emit           Send, schedule, and cancel events
  external:<service>    Call an approved External service (disallowed in bundled apps)
  model:<name>          Call a named catalog-approved model via aidash.model.generate
  agent:<name|policy>   Run an approved Agent or Generation Policy (disallowed in bundled apps)

App-bundled Script tools allow Python or TypeScript (Deno), never shell.
""",
    "examples": """Example Script tools (JSON on stdin, JSON on stdout)

1. Pure invoice ID normalization (Python):
   import json, re, sys
   data = json.load(sys.stdin)
   cleaned = re.sub(r"[^A-Z0-9]+", "-", data["raw"].strip().upper()).strip("-")
   print(json.dumps({"invoice_id": cleaned}))

2. Pure lab measurement summary (TypeScript / Deno, zero permissions):
   const input = JSON.parse(await new Response(Deno.stdin.readable).text());
   const values: number[] = input.values;
   const mean = values.reduce((a, b) => a + b, 0) / values.length;
   console.log(JSON.stringify({ count: values.length, min: Math.min(...values), max: Math.max(...values), mean }));
""",
}

OVERVIEW = """aidash — Script SDK CLI and reference (#1657)

Usage:
  aidash help [topic]
  aidash me
  aidash notify --title TEXT --body TEXT [--link URL] [--idempotency-key KEY]
  aidash data records <query|get|versions|aggregate|insert|update|delete|restore|batch> ...
  aidash data <tasks|runs|drive|drive-content|people|duties|decisions|spend|settings> ...
  aidash events <send|send-later|cancel> ...
  aidash tools <get|call> ...
  aidash model generate --model NAME --input TEXT_OR_JSON [--node NODE] [--instructions TEXT] [--schema JSON] [--max-output-tokens N] [--retry-key KEY]
  aidash agent <run|start> ...
  aidash log <debug|info|warn|error|write> ...

Topics: {topics}
"""


def get_help(topic: str | None = None) -> str:
    """Return help text for the overview or a named topic."""
    if not topic:
        return OVERVIEW.format(topics=", ".join(TOPICS))
    normalized = topic.strip().lower()
    if normalized not in TOPICS:
        valid = ", ".join(TOPICS)
        raise KeyError(f"unknown help topic '{topic}'. Available topics: {valid}")
    return TOPICS[normalized]
