# Authoring and Customizing Tenant Apps

Always build new Tenant Apps from the standard modular template (`apps/template/`, returned by `app_scaffold`), and always customize existing apps by forking them into a new derived version rather than writing a monolithic `server.ts`.

## 1. Standard Modular Folder Layout

```text
<app-dir>/
  app.json              # AppManifest (schema_version: 1, SRI CDN deps, settings_schema)
  server.ts             # Thin entrypoint (<= 400 lines): wire AppApiClient + Router
  lib/                  # Zero-dependency app framework utilities (from apps/template/lib/)
    html.ts             # SafeHtml + auto-escaping html`...`, raw(), joinHtml(), when(), attrs()
    htmx.ts             # htmlResponse(), htmxResponse(), oobSwap(), clearSlot(), htmxErrorAlert()
    router.ts           # URLPattern-based Router with Viewer Token enforcement & error handling
    app_api.ts          # AppApiClient (GraphQL, token redaction, error mapping, paginate())
    forms.ts            # FormParser (422 validation for FormData fields)
    format.ts           # Time-zone, number, delta, and duration formatters
  api/
    queries.ts          # GraphQL query/mutation strings (never .graphql files)
    client.ts           # Small targeted read/write methods per route
  domain/
    model.ts            # Pure types, parsing, and calculations (zero I/O)
  views/
    components.ts       # Reusable badges, alerts, cards, drawerShell
    main.ts             # Main `/view` HTMX fragment and partial cards
    drawers.ts          # `/forms/*` HTMX drawer fragments
  routes/
    index.ts            # registerRoutes(router)
    views.ts            # GET /, GET /view, GET /forms/*
    actions.ts          # POST/PATCH/DELETE mutations
  static/
    index.html          # HTMX 2.0.4 + SSE shell consuming /_aidash/theme.css
    app.js              # Bridge, theme/locale sync, drawer close, fold persistence
    styles.css          # Night Ops dark/light stylesheet
  tests/
    lib_test.ts         # Utility tests
    server_test.ts      # HTTP handler tests with mocked App API fetch
```

## 2. Best Practices Enforced by the Template

- **Keep `server.ts` thin (<= 400 lines):** Wire `AppApiClient`, `Router`, and `registerRoutes(router)` only; put GraphQL in `api/`, pure rules in `domain/`, HTML in `views/`, and handlers in `routes/`.
- **Auto-escaping HTML (`lib/html.ts`):** Build every HTML fragment with `` html`...` `` so every interpolated value is escaped automatically. Reserve `raw(...)` strictly for trusted static fragments. Never assemble HTML with plain template strings and manual `escapeHtml(...)` calls.
- **Declarative routing (`lib/router.ts`):** Register routes with `router.get("/forms/items/:id", ...)` and `router.post("/items", ...)` backed by `URLPattern` instead of regex `if` chains.
- **Load only what each route needs:** `GET /forms/*` should fetch only placement/form metadata instead of reloading every list record; `POST` mutations should avoid double-loading full pages when a partial swap + `clearSlot("drawer-slot")` OOB + `HX-Trigger: app-refresh` suffices.
- **Typed form parsing (`lib/forms.ts`):** Use `FormParser.fromRequest(request)` so invalid inputs consistently return HTTP `422` without crashing or leaking tokens.
- **Time zones:** Always format timestamps in `viewer.timeZone` (and `viewer.locale`) using `formatInTimeZone(...)` from `lib/format.ts`.

## 3. Workflow: Creating a New App

1. **Check existing apps first:** Call `app_find` to confirm no built-in or installed app already covers the need with Placement settings alone.
2. **Scaffold from template:**
   ```json
   {
     "source": "template",
     "slug": "invoice-tracker",
     "app_id": "custom.invoice-tracker",
     "name": "Invoice Tracker",
     "description": "Track incoming invoices and approval status.",
     "version": "0.1.0"
   }
   ```
   Call `app_scaffold` with these parameters. It returns `manifest` and `files` (all files from `apps/template/` with `app.json` and `static/index.html` updated).
3. **Edit and test in the Scratch Space:** Save the scaffolded files into a working directory (using `file_save` / `apply_patch`), implement your `api/`, `domain/`, `views/`, `routes/`, `static/`, and `tests/`, and run `deno test <dir>/tests/` via `shell`.
4. **Validate before registering:** Call `app_validate` with the final `{ manifest, files }`. Fix all reported `errors` and review any `warnings` (such as `server.ts` line limit or missing `lib/html.ts`).
5. **Register and request approval:** Call `app_register` with `{ manifest, files, request_approval_node: "<node>", reason: "..." }` (or call `app_register` followed by `app_request`).
6. **Approve, hand over & place:** Approve the version you wrote with `catalog_review_approve`, or leave the request open when the administrator wants to review it. Report `<app_id>@<version>` and its Declared Effects, and ask a person to try the version and put it into service. After that, call `app_place` to place it on the target Node or Tenant.

## 4. Workflow: Customizing an Existing App

Use this workflow when a team wants to adapt a built-in app (such as `aidash.reports` or `aidash.collection-view`) or an installed Tenant App (for example, adding custom columns, changing layout/sections, adding a domain-specific calculation, or bundling a helper Script tool):

1. **Inspect the base app:** Call `app_find` to check the base app's `app_id`, `source`, current `versions`, `declared_effects`, and `settings_schema`.
   - If the requested customization is already supported by `settings_schema`, prefer updating Placement settings with `app_place` instead of forking code.
2. **Fork the source with `app_scaffold`:**

   ```json
   {
     "source": "existing",
     "from_app_id": "aidash.reports",
     "slug": "exec-reports",
     "app_id": "custom.exec-reports",
     "name": "Executive Reports",
     "version": "1.0.0"
   }
   ```

   - For upgrading a previously registered custom app, pass its `app_id` and bump `version` (for example `1.0.0` -> `1.1.0`), setting `from_app_id` to the same `app_id` and `from_version: "1.0.0"`.
   - `app_scaffold` returns the base app's full source files with updated `app.json` (`source: "marketplace"`, new `id`/`version`/`name`) and `customized_from: "<from_app_id>@<from_version>"`.

3. **Apply focused edits & preserve compatibility:**
   - Keep Record schemas backward-compatible (use RFC 7396 Merge Patch; never break existing fields read by other Placements).
   - If the forked base app is a legacy single-file app and your changes are substantial, consider introducing `lib/html.ts` / `lib/router.ts` or isolating new views/routes in separate modules.
   - Add or update Deno tests in `tests/` (or `server_test.ts`) covering every customized behavior and run `deno test`.
4. **Validate and register the customized version:**
   - Call `app_validate` with `{ manifest, files }`.
   - Call `app_register` with `{ manifest, files, customized_from: "<from_app_id>@<from_version>", request_approval_node: "<node>", reason: "..." }`.
5. **Rollout safely:** Approve the version you wrote with `catalog_review_approve` (or leave that to the administrator). After a person puts it into service, create a new Placement with `app_place` (or point an existing custom app's Serving Version to the new version). Because the original app stays untouched, teams can verify side by side and switch back cleanly.

## 5. Workflow: Merging a Newer Original

When the app a customized app came from gets a new version, Tenant Administrators are told, and `app_find` shows it as `upstream_update`. Merge it only when an administrator asks:

1. Call `app_scaffold` with `{ "source": "upstream", "app_id": "custom.exec-reports" }`. `mergeable: false` in `upstream_update` means the Listing no longer allows customization: say so and stop.
2. Save the returned `files`. They already hold everything only the original changed (`taken`).
3. Settle each entry of `conflicts`: `files` has the customized side, `base` the original before and `upstream` the original now; `null` means the file is not there. Keep what the customization was for and carry the original's fix over. `app.json` is always listed: carry over new settings, Declared Effects and bundled tools the merged code needs.
4. Run `deno test`, then `app_validate`, then `app_register` with the returned `customized_from`.
5. Approve and hand over as for any version. Report new Declared Effects explicitly.
