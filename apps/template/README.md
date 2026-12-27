# Aidash Tenant App Template

Starter template for building Aidash Tenant Apps (both built-in apps under
`apps/builtin/<slug>/` and Marketplace app packages) on Deno 2 + HTMX with zero
external runtime dependencies (`--cached-only`, `--allow-net=api.aidash.internal`).

## Creating a new app

Run the scaffold script from the repository root:

```bash
scripts/new-app.sh my-app --name "My App" --source builtin
```

For a Marketplace package outside `apps/builtin/`:

```bash
scripts/new-app.sh my-app --name "My App" --source marketplace --dir private/apps/my-app
```

## Folder structure

```text
<app-dir>/
  app.json              # AppManifest (validated by app-check)
  server.ts             # Thin entrypoint (<= 400 lines): wire AppApiClient + Router
  lib/                  # Shared zero-dependency app utilities (copy with template)
    html.ts             # SafeHtml + auto-escaping html`...`, raw(), joinHtml(), attrs()
    htmx.ts             # htmlResponse(), htmxResponse(), oobSwap(), clearSlot()
    page.ts             # Reads static/index.html for `GET /`
    router.ts           # URLPattern-based Router with Viewer Token & error handling
    app_api.ts          # AppApiClient (GraphQL, token redaction, error mapping, pagination)
    forms.ts            # FormParser (422 validation for FormData)
    format.ts           # Time-zone, number, delta, and duration formatters
  api/                  # App-specific GraphQL query strings (.ts, never .graphql) & client
    queries.ts
    client.ts
  domain/               # Pure business logic & types (zero I/O)
    model.ts
  views/                # HTMX HTML fragment builders using lib/html.ts
    components.ts
    main.ts
    drawers.ts
  routes/               # Thin HTTP route handlers (fetch only what each route needs)
    index.ts
    views.ts
    actions.ts
  static/               # Gateway-served shell assets
    index.html          # HTMX 2.0.4 + htmx-ext-sse 2.2.4 + /_aidash/theme.css
    styles.css          # Night Ops dark/light stylesheet
  tests/                # Deno unit and HTTP handler tests
    lib_test.ts
    server_test.ts
```

## Conventions

- Keep `server.ts` thin; place GraphQL queries/adapters in `api/`, pure rules in `domain/`, HTML builders in `views/`, and route handlers in `routes/`.
- Always build HTML with `` html`...` `` from `lib/html.ts` so every interpolated value is escaped automatically. Never build HTML via raw template strings with manual `escapeHtml(...)` calls.
- Register routes on `Router` (`lib/router.ts`, backed by `URLPattern`) instead of regex `if` chains.
- Load only the data each route needs (for example, `GET /forms/*` should not reload full list views).
- Prefer partial HTMX swaps + `HX-Trigger` over re-rendering the entire page on every mutation.
- Fix a helper in `lib/` here first, then copy it: `static_checks.py tenant-apps` keeps the built-in apps' copies the same bytes as these. An app's own helpers go beside them under other names.
- Write no script. `/_aidash/bridge.js`, which every page loads, opens dashboard screens for `data-open-target`/`data-open-id`/`data-open-params` (JSON), keeps `<details data-section-id>` as the viewer left them, says in `[data-aidash-notice]` when a request got no answer, and closes the dialog a form is in on `HX-Trigger: aidash:close`. HTML and CSS do the rest: `<dialog>` with `command`/`commandfor` for a drawer, `popover` for a menu, `form:has(...)` for fields that depend on a choice.
- A form's `hx-target` is the place for its errors; the route retargets what it returns on success.
- Never add `.graphql` or `.gql` files inside an app package (`app-check` rejects them).

## Verification

```bash
deno test apps/template/tests/
./target/debug/app-check apps/template
python3 scripts/static_checks.py tenant-apps
```
