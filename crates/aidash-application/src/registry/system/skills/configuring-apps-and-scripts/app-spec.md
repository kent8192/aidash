# Tenant App Specification

Every Aidash Tenant App is a self-contained directory packaged with `app.json`, a Deno 2 TypeScript HTTP entrypoint, and static assets served through the Aidash Preview Gateway.

## 1. Manifest (`app.json`)

```json
{
  "schema_version": 1,
  "id": "acme.my-app",
  "version": "0.1.0",
  "name": "My App",
  "description": "Concise description of what the app shows and does.",
  "source": "marketplace",
  "entry": "server.ts",
  "static_dir": "static",
  "declared_effects": ["records:read", "records:write"],
  "bundled_tools": [],
  "cdn_dependencies": [
    {
      "name": "htmx.org",
      "version": "2.0.4",
      "url": "https://cdn.jsdelivr.net/npm/htmx.org@2.0.4/dist/htmx.min.js",
      "integrity": "sha384-HGfztofotfshcF7+8n44JQL2oJmowVChPTg48S+jvZoztPfvwD79OC/LTtG6dMp+",
      "crossorigin": "anonymous"
    },
    {
      "name": "htmx-ext-sse",
      "version": "2.2.4",
      "url": "https://cdn.jsdelivr.net/npm/htmx-ext-sse@2.2.4/dist/sse.min.js",
      "integrity": "sha384-A986SAtodyH8eg8x8irJnYUk7i9inVQqYigD6qZ9evobksGNIXfeFvDwLSHcp31N",
      "crossorigin": "anonymous"
    }
  ],
  "settings_schema": {
    "$schema": "https://json-schema.org/draft/2020-12/schema",
    "$id": "https://aidash.internal/apps/marketplace/my-app/settings.schema.json",
    "title": "My App Placement Settings",
    "type": "object",
    "additionalProperties": false,
    "properties": {}
  }
}
```

### Validation rules (`app_validate` / `app-check`)

- `schema_version`: must be `1`.
- `id`: 1–128 chars, starts with `[a-z0-9]`, allowed `[a-z0-9._-]`. Never reuse a built-in `aidash.*` ID when registering a custom app; pick a Tenant-scoped ID (for example `custom.<slug>` or `<tenant>.<slug>`).
- `version`: valid Semantic Versioning string (`MAJOR.MINOR.PATCH`). Versions are immutable once registered.
- `entry`: safe relative `.ts` path present in `files` (default `server.ts`), exporting `export default { fetch(request: Request): Promise<Response> | Response }`.
- `static_dir`: safe relative directory (default `static`). Files under `static/` must never shadow `_aidash` or `__aidash`.
- **Forbidden files:** symlinks, `..` traversal paths, duplicate paths, and any `.graphql` / `.gql` / `.graphqls` files. Keep GraphQL query strings inside `.ts` modules (for example `api/queries.ts`).
- `declared_effects`: subset of `records:read`, `records:write`, `aidash:tasks`, `aidash:runs`, `aidash:people`, `aidash:duties`, `aidash:decisions`, `aidash:spend`, `aidash:settings`, `notify`, `events:emit`, `model:<name>`.
- `agents`: optional `{ id, purpose, agent? }` entries, one per place that asks an Agent (section 6).
- `bundled_tools`: optional Python (`.py`) or Deno (`.ts`) Script tools bundled inside the package (`shell` is forbidden). Each needs `examples` (one or more `{ name, input, expected_output }` or `{ name, input, expected_error }`), which run when the version is registered, and may set `input_schema`, `output_schema`, `dependencies`, `data_flows` (`script-tools.md`) and `replay` (omitted: `read_only` without write effects, else `unsafe`). It is registered as the Script tool `<app id>.<tool>@<app version>`. Bundled tools cannot declare `external:<service>` or `agent:<name|policy>`, and their Declared Effects are unioned with the app's effects in Approval Review.
- `duty_templates`: optional `{ id, version, path }` entries, each naming a JSON file of the package (section 5).
- `cdn_dependencies`: must use HTTPS on the Deployment CDN allowlist (for example `cdn.jsdelivr.net`), pin an exact version in the URL, and include a valid Subresource Integrity (`sha256-`/`sha384-`/`sha512-`) digest.
- `settings_schema`: valid JSON Schema Draft 2020-12 object schema used by `app_place` to validate Placement `settings`.

## 2. App Pod Runtime Constraints

- Runs on **Deno 2** with `--no-prompt --cached-only --allow-net=api.aidash.internal,unix:<sock> --allow-read=/app/pkg,...`.
- **Zero external runtime dependencies** in TypeScript server code: do not import from `https://`, `jsr:`, or `npm:` inside `server.ts` or its modules. Use standard Web APIs (`Request`, `Response`, `URLPattern`, `FormData`, `Intl.DateTimeFormat`, `fetch`) and relative imports inside the package (`./lib/...`, `./api/...`, `./views/...`, `./routes/...`).
- Every request forwarded by the Preview Gateway carries `x-aidash-viewer-token` (a 60-second Viewer Token scoped to the viewer, app version, and App Placement). Never log or leak this token in HTML or error messages.

## 3. Gateway Assets, Theme, SSE, and Bridge

The Preview Gateway serves reserved paths under `/_aidash/`:

- `/_aidash/theme.css`: Aidash Night Ops dark and light CSS custom properties (`--aidash-background`, `--aidash-surface`, `--aidash-foreground`, `--color-primary`, etc.).
- `/_aidash/events`: Server-Sent Events that say what changed without waking an idle App Pod. Connect with `<body hx-ext="sse" sse-connect="/_aidash/events">` and refetch with `hx-trigger="sse:data_change"`. Every change of a declared kind is a `data_change` event with `{ kind, node }`; a change of Aidash data is also an event named after its kind (`tasks`, `duties`, …), so a section can listen for its own. Events carry no data and may arrive some seconds late.
- `/_aidash/bridge.js`: the parent-frame bridge, and the only script most apps need. It sets the theme and language, and does what these attributes ask:
  - `data-open-target`, `data-open-id`, `data-open-params='{"node":"sales"}'` on a button: ask the dashboard to open it (`aidash:open` below; `aidashBridge.open(target, id, params)` does the same).
  - `<details data-section-id="...">`: stays as the viewer left it across swaps; `data-fold="narrow"` starts it closed on a narrow screen.
  - `<p data-aidash-notice role="alert"></p>`: says when a request got no answer. Hide it while `:empty`.
  - `HX-Trigger: aidash:close` on the answer to a form: closes the `<dialog>` the form is in.
- **CSP / no inline JS:** Never use inline `<script>` blocks or `onclick=`/`onchange=` attributes. Drive interactions with HTMX (`hx-get`, `hx-post`, `hx-target`, `hx-swap`, `hx-swap-oob`, `HX-Trigger`) and plain HTML and CSS: `<dialog>` with `command`/`commandfor` for a drawer, `popover` for a menu, `form:has(...)` for fields that depend on a choice. Add a script of your own, as a static file, only for what none of these can do, such as drag and drop.
- **Parent-frame messages:**
  - Incoming `aidash:context`: `{ type: "aidash:context", theme: "dark" | "light", locale: string }` — update `data-theme` and `lang` on `<html>`.
  - Outgoing `aidash:open`: `{ type: "aidash:open", target: "card" | "run" | "drive_version" | "duty_template" | "duty" | "catalog_request", id: string, params?: Record<string, string> }` — ask the dashboard shell to open a native Aidash view. `params.node` names the item's Node; without it the Node the app is open in is used. `duty_template` opens a dialog instead (section 5). Never pass `settings` through the browser bridge.

## 4. Security & Data Access Rules

- `GET` and `HEAD` requests receive a **read-only** Viewer Token, which also refuses notices, events, models and Agents; mutations require `POST`/`PUT`/`PATCH`/`DELETE` with `Sec-Fetch-Site: same-origin`.
- Read Placement settings live from the App API (`query { placementSettings { placementId node name settings } }`), never from query strings or browser `postMessage`.
- All App API calls go to `${AIDASH_API_URL ?? "http://api.aidash.internal/"}api/app` with `Authorization: Bearer <viewerToken>` and JSON body `{ query, variables }`.
- Collection record updates use **RFC 7396 JSON Merge Patch** with optimistic concurrency (`expectedVersion`), keeping data compatible across app version upgrades and rollbacks.
- Every non-null filter, sort, `groupBy`, and aggregate field in Collection queries requires an explicit `valueType` (`text`, `number`, `integer`, `boolean`, `datetime`).
- Viewer-scoped Aidash data (`settings`, `people`, `decisions`, `tasks`, `duties`, `spend`) is strictly filtered by the viewer's permissions and the Placement's Node scope.
- **Refusals** arrive as GraphQL errors with `extensions.code`: `UNAUTHORIZED`, `FORBIDDEN` (also an undeclared effect), `NOT_FOUND`, `CONFLICT`, `VERSION_CONFLICT`, `INVALID`, `UNPROCESSABLE`, `RULE_VIOLATION`, `DUPLICATE_KEY`, `BROKEN_REFERENCE`, `QUOTA_EXCEEDED`, `REFUSED`, `BUDGET_EXHAUSTED`, `UNAVAILABLE`, `INTERNAL`. `lib/app_api.ts` maps each to an HTTP status.
- `startAgent` without `threadId` opens a Thread for the viewer in the given `node`.

## 5. Duty Templates

An app cannot create a Duty. It opens a template with the blanks filled in, `aidashBridge.open("duty_template", "<template id>", { node, ...params })`; the person reads what the Duty does and when, chooses the Agent, and creates it with its triggers as themselves.

```json
{
  "id": "weekly-check",
  "version": "1.0.0",
  "name": "Weekly check",
  "description": "Checks the chosen board every Monday.",
  "parameters": {
    "board": { "type": "text" },
    "hour": { "type": "integer", "default": 9, "minimum": 0, "maximum": 23 },
    "after": { "type": "uuid_list" }
  },
  "duty": {
    "title": "Check ${board}",
    "mission": "Tell me when a card on ${board} is late.",
    "watcher_tool": "${tool:late-cards}",
    "watcher": {
      "every_seconds": 900,
      "cron": { "expression": "0 ${hour} * * 1", "time_zone": "Asia/Tokyo" }
    }
  },
  "triggers": [
    {
      "for_each": "after",
      "trigger": { "kind": "duty_completed", "source_duty_id": "${item}" }
    }
  ]
}
```

- `parameters`: `text` (`default`, `options`), `integer` (`default`, `minimum`, `maximum`) or `uuid_list` (ids separated by commas; a long list goes on in `<name>_2`, `<name>_3`, …). Values are strings of at most 1,024 characters. An undeclared or missing one is refused. `node` always exists.
- `${name}` is the value; a string that is only `${name}` keeps its type. `${tool:<name>}` is this version's bundled tool. In Python `source` only `${name:json}`, a literal, is filled in; shell and TypeScript `source` stay as written.
- `duty` is a Duty definition without an Agent or Playbook. A Watcher with `cron` runs at those clock times, at least `every_seconds` apart.
- `triggers` are Duty Triggers as `duty_create` takes them, except `webhook` and `watcher`. `for_each` makes one per id, `${item}`.
- A template sets no `agent`, `task_model`, `approval_mode`, `scratch_space_id` or `goal`; the person's own choices and defaults apply. The dialog shows the instructions, the scripts' code and every Script tool named.
- `app_validate` fills in every template with sample values and refuses one that makes no valid Duty.

## 6. Agents

```json
"agents": [
  { "id": "check", "purpose": "Checks an invoice", "agent": "acme.reviewer" },
  { "id": "summarize", "purpose": "Writes the monthly summary" }
]
```

- `id` names the place; keep it across versions. `purpose` is one line the approver and administrators read.
- `agent` is `<id>` (the newest version the Node approves) or `<id>@<version>`. It is used as it is. Without it, whoever approves the version chooses the Agent. That choice stays for the same `id` in later versions.
- Name the Agent when the app depends on that one, and leave it out when the Tenant's own Agent fits. Never let Placement `settings` name an Agent.
- Ask it with `startAgent(input: { place: "check", node, title, prompt, eventKey })` from a `POST`. The effect `agent:<name>` follows from the entry; do not declare it.
- `query { appAgents(node: "…") { id agent available reason } }` works in a `GET`. Disable the button of an Agent that is not `available` and show why: `NOT_APPROVED` (the Tenant Administrators have been told) or `NOT_ALLOWED` (this viewer may not use it). Never ask another Agent instead.
- When you approve such an app yourself, pass the choices to `catalog_review_approve` as `agents`: `{ "summarize": "acme.writer" }`.
