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
- `declared_effects`: subset of `records:read`, `records:write`, `aidash:tasks`, `aidash:runs`, `aidash:people`, `aidash:duties`, `aidash:decisions`, `aidash:spend`, `aidash:settings`, `notify`, `model:<name>`.
- `bundled_tools`: optional Python (`.py`) or Deno (`.ts`) Script tools bundled inside the package (`shell` is forbidden). Bundled tools cannot declare `external:<service>` or `agent:<name|policy>`, and their Declared Effects are unioned with the app's effects in Approval Review.
- `cdn_dependencies`: must use HTTPS on the Deployment CDN allowlist (for example `cdn.jsdelivr.net`), pin an exact version in the URL, and include a valid Subresource Integrity (`sha256-`/`sha384-`/`sha512-`) digest.
- `settings_schema`: valid JSON Schema Draft 2020-12 object schema used by `app_place` to validate Placement `settings`.

## 2. App Pod Runtime Constraints

- Runs on **Deno 2** with `--no-prompt --cached-only --allow-net=api.aidash.internal,unix:<sock> --allow-read=/app/pkg,...`.
- **Zero external runtime dependencies** in TypeScript server code: do not import from `https://`, `jsr:`, or `npm:` inside `server.ts` or its modules. Use standard Web APIs (`Request`, `Response`, `URLPattern`, `FormData`, `Intl.DateTimeFormat`, `fetch`) and relative imports inside the package (`./lib/...`, `./api/...`, `./views/...`, `./routes/...`).
- Every request forwarded by the Preview Gateway carries `x-aidash-viewer-token` (a 60-second Viewer Token scoped to the viewer, app version, and App Placement). Never log or leak this token in HTML or error messages.

## 3. Gateway Assets, Theme, SSE, and Bridge

The Preview Gateway serves reserved paths under `/_aidash/`:

- `/_aidash/theme.css`: Aidash Night Ops dark and light CSS custom properties (`--aidash-background`, `--aidash-surface`, `--aidash-foreground`, `--color-primary`, etc.).
- `/_aidash/events`: pointer-only Server-Sent Events stream emitting `data_change` notifications without waking idle App Pods. Connect via `<body hx-ext="sse" sse-connect="/_aidash/events">`.
- `/_aidash/bridge.js`: parent-frame bridge helper.
- **CSP / no inline JS:** Never use inline `<script>` blocks or `onclick=`/`onchange=` attributes. Load behavior from `/app.js` and drive interactions with HTMX (`hx-get`, `hx-post`, `hx-target`, `hx-swap`, `hx-swap-oob`, `HX-Trigger`).
- **Parent-frame messages:**
  - Incoming `aidash:context`: `{ type: "aidash:context", theme: "dark" | "light", locale: string }` — update `data-theme` and `lang` on `<html>`.
  - Outgoing `aidash:open`: `{ type: "aidash:open", target: "card" | "run" | "drive_version" | "duty_template", id: string, params?: Record<string, string> }` — ask the dashboard shell to open a native Aidash view. Never pass `settings` through the browser bridge.

## 4. Security & Data Access Rules

- `GET` and `HEAD` requests receive a **read-only** Viewer Token; mutations require `POST`/`PUT`/`PATCH`/`DELETE` with `Sec-Fetch-Site: same-origin`.
- Read Placement settings live from the App API (`query { placementSettings { placementId node name settings } }`), never from query strings or browser `postMessage`.
- All App API calls go to `${AIDASH_API_URL ?? "http://api.aidash.internal/"}api/app` with `Authorization: Bearer <viewerToken>` and JSON body `{ query, variables }`.
- Collection record updates use **RFC 7396 JSON Merge Patch** with optimistic concurrency (`expectedVersion`), keeping data compatible across app version upgrades and rollbacks.
- Every non-null filter, sort, `groupBy`, and aggregate field in Collection queries requires an explicit `valueType` (`text`, `number`, `integer`, `boolean`, `datetime`).
- Viewer-scoped Aidash data (`settings`, `people`, `decisions`, `tasks`, `duties`, `spend`) is strictly filtered by the viewer's permissions and the Placement's Node scope.
