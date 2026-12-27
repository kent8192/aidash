# Duties, Routers, Watchers, and Events

A **Duty** always acts for its Requester (ADR 0142). An event is input, never a Requester, and never grants authority.

## Routers and Watchers

- A Router or a Watcher is either inline code on the Duty (`router`, `watcher.script`; no version approval of its own) or a registered Script tool version (`router_tool`, `watcher_tool`, e.g. `"normalize-invoice@1.2.0"`). Give one or the other. A Watcher always needs `watcher.every_seconds` (60 or more), also beside `watcher_tool`. With `watcher.cron` (`{ "expression", "time_zone" }`) it runs at those clock times instead, never sooner than `every_seconds` after its last run.
- Both forms read the same input: a Router `{"event", "trigger": {"id", "kind"}, "open_tasks"}`, a Watcher `{}`. As an inline script they read it on stdin; a Script tool's input schema must accept it, and its output schema must describe the Router's or Watcher's answer.
- A Router answers one of `{"action": "drop"}`, `{"action": "act"}`, `{"action": "task", "title", "description", "key"?, "conductor"?}` and `{"action": "deliver", "task_id", "input"}`. With `key`, work still open under that key gets the event instead of a second start. With `"conductor": {"goal": "..."}`, the Conductor does the work. See `keeping-a-condition-true.md`.
- A Duty names one of an Agent, a Playbook or the Conductor (`"conductor": true`, which needs a `goal`). `duty_create` and `duty_update` take the first two; set the Conductor with `aidash_api`.
- A named Script tool must be approved for the Duty's Node and need no person's approval per call; otherwise the event stops with the reason.
- `duty_create` and `duty_update` carry no scripts. Set `router`, `router_tool`, `watcher`, `watcher_tool`, and `allowed_script_tools` with `aidash_api` on `PATCH /api/duties/{id}`.
- **Inline scripts may read Records only** via `aidash.data.records` (plus pure computation). They may **not** read Aidash data kinds, send or cancel events, or call `aidash.model.generate` or `aidash.agent.*`.
- To let a Router or Watcher invoke a model, an Agent, or an External service, register that logic as a Script tool, approve it for the Duty's Node, and list its exact version in the Duty's `allowed_script_tools`.
- An inline Router or Watcher may call only the Script tool versions listed in `allowed_script_tools`, each approved for the Duty's Node.

## Duty Triggers and event intake

Every event is recorded in the unified intake before delivery (ADR 0214). Attach triggers with `duty_create` or `duty_update`. What the Conductor reached for a Duty comes back to its Router as a `conductor_result` event without a trigger:

- **`topic` trigger:** Subscribes to events sent to a topic on a Node (requires `node.read` on that Node at setup and delivery).
- **`data_change` trigger:** Subscribes to pointer-only Record change events for a Collection on a Node. Include a `filter` search condition so busy Collections filter at delivery (`EventOutcome::Filtered`) instead of waking a Router Pod for every write.
- **`webhook` trigger:** Add it with `aidash_api` on `POST /api/duties/{id}/triggers`. You never receive its signing secret: the answer has `secret: null` and `secret_issued: false`, and the webhook refuses every request until a person issues the secret. Tell the person to open the Duty, press **Issue signing secret** on the trigger, and set the value shown once, with the trigger's `url`, at the sender. You cannot issue or replace it.
- **`while_busy` policy:**
  - `"skip"` (default) — Skips overlapping events when no Router is set.
  - `"all"` — Processes every accepted event in recorded order (waits while paused, stopped, or over Budget).
  - `"latest_per_key"` — A newer event with the same `key` supersedes an unstarted waiting event (the superseded record stays visible).
- **`allow_own_events`:** Off by default so a Duty does not wake from its own Tasks. Chains of causes across Duties (including Delayed Events) stop at depth 8; the ninth event is skipped with reason `"chain too deep"`.

## Declaring a KPI for a Duty you create

The built-in Reports app shows how each Duty serves the team's KGIs. After `duty_create`, declare what the Duty is measured by:

1. Read the KGIs your requester may see with `record_query` on the `kgi` Collection of the Duty's Node and of the Tenant's default Node (`status` is `active`). If no KGI fits, or the Duty's Node has no `kpi` Collection, declare nothing: a Duty without a KGI is allowed, and Reports lists it.
2. Write one Record per KPI, at most 3 for a Duty, to the `kpi` Collection of the Duty's Node with `record_write`:

```json
{
  "name": "Invoices filed on time",
  "unit": "invoices",
  "direction": "higher_is_better",
  "target": 40,
  "period": "month",
  "aggregation": "sum",
  "timeZone": "Asia/Tokyo",
  "measurementMethod": "aidash_records",
  "scriptToolVersion": "aidash.reports.measure-throughput@1.0.0",
  "kgiId": "<id of the KGI Record>",
  "dutyId": "<id of the Duty>",
  "status": "active"
}
```

- `direction` is `higher_is_better` or `lower_is_better`; `period` is `week`, `month`, `quarter`, or `cumulative`; `aggregation` is `sum`, `count`, `latest`, or `average`.
- `aidash_records` with the tool above counts the Duty's completed Tasks. Use `self_reported`, without `scriptToolVersion`, only when nothing else can measure it: a number a model wrote is shown as self-reported and never counts for a KGI.
- Reports shows the KPI at once as uncertified and proposed by an Agent. Tell your requester that a person can certify it there. Never write a KGI or a Certification: from an Agent they count for nothing.

## Sending, scheduling, and cancelling events

- You yourself: call `event_emit` (requires `node.use`; pass optional `key`, and optional RFC 3339 `deliver_at` + `key` for a Delayed Event) and `event_cancel`. Both act on a topic of the Node you name.
- From apps and Script tools that declare `events:emit`: call `aidash.events.send`, `aidash.events.send_later` (with required `key` and either `delay_seconds` or RFC 3339 `deliver_at`), and `aidash.events.cancel` (by `topic` and `key`).
- Delayed Events have 15-second delivery granularity and join the Duty's event order at their delivery time.
- Remember: an Agent or Script tool running in a Duty cannot write raw Collection SQL; use `record_query` / `record_write` or `aidash.data.records.*`.

## Retries and redelivery

Aidash retries failures **before** a Task starts (growing intervals, no attempt cap). Failures **after** a Task starts are never automatically retried (ADR 0106); inspect them in the Duty's Events panel and redeliver manually under the same event ID so downstream idempotency keys remain valid.
