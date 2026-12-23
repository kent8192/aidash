# Finding, Building, Customizing, and Placing Apps

Tenant Apps come from **built-in apps** (shipped with Aidash, such as Collection View and Reports, needing no approval) and **Registry/Marketplace apps** (either imported from Marketplace or authored/customized for the Tenant, validated automatically, and approved per version by a human approver).

**Approval & Serving boundary:** The Tenant Configurator can find, scaffold, customize, validate, register, request approval for, and place apps, **but it never approves its own app version and never chooses, switches, or rolls back an app's `serving_version`**. A human approver reviews the unified Declared Effects in Approval Review, approves the version, and selects the Serving Version.

## What you can do

### `app_find` (read-only)

Search available built-in and installed Tenant Apps before authoring a new one. Inspect each candidate's `app_id`, `source`, Declared Effects, `settings_schema`, `versions`, `serving_version`, and bundled Script tools (`<app>.<tool>@<version>`).

### `app_scaffold` (read-only)

Return a ready-to-edit Tenant App package file map (`manifest` + `files`) for either:

- **New app (`source: "template"`, default):** Copies the standard modular `apps/template/` layout (`server.ts`, `lib/{html,htmx,router,app_api,forms,format}.ts`, `api/`, `domain/`, `views/`, `routes/`, `static/`, `tests/`) with `app.json` and `static/index.html` pre-filled for your `slug`, `name`, `app_id`, and `version`.
- **Customize an existing app (`source: "existing"`, `from_app_id`, optional `from_version`):** Forks an existing built-in app (such as `aidash.reports` or `aidash.collection-view`) or an installed Tenant App version into a new derived `app_id` (or bumped `version`), returning its full source files plus `customized_from: "<from_app_id>@<from_version>"`. The original built-in or upstream version remains untouched so teams can compare or roll back safely.

### `app_validate` (read-only)

Run the exact package validator (`validate_package_bundle` — same rules as `app-check`) plus modular template checks against `{ manifest, files }`. Returns `{ ok, manifest_digest, effective_effects, errors, warnings }`. Always run `app_validate` (and `deno test` in the Scratch Space) before calling `app_register`.

### `app_register` (writes Registry; approval required)

Validate and register a new or customized app version (`source: "marketplace"`, `approved: false`) in the Tenant Registry with its full `package_files`, `static/` assets, bundled Script tool sources, and optional `customized_from` lineage.

- Pass `request_approval_node` (and optional `reason`) to open a Catalog Approval Request immediately in the same step, or call `app_request` afterward.
- Updating an existing app creates a new immutable semantic version (for example `1.0.0` -> `1.1.0`); existing versions are never overwritten.

### `app_request` (writes Approval Request; approval required)

Open a Catalog Approval Request for a registered app version on a Node. Approval Review displays the unified Declared Effects of the app version and every bundled Script tool (`records:read`, `records:write`, `aidash:<kind>`, `notify`, `model:<name>`). Bundled tools cannot declare `external:<service>` or `agent:<name|policy>`.

### `app_place` (writes Placement; approval required)

Create, update, or remove an **App Placement** (a placed app with a stable origin under `/nodes/<node>/apps/<placement>/<path>`) in one Node (for Node administrators) or across the Tenant (for Tenant Administrators).

- `app_place` validates Placement `settings` against the app's `settings_schema` and returns structured validation errors when invalid.
- One app can be placed many times with different settings (for example, an invoice board and a CI summary as two Placements of Collection View).
- Settings never widen the app version's Declared Effects or approval scope, so updating settings needs no new approval.
- Who may open a Placement can be narrowed within its approval, never widened.

## Read next

- `app-spec.md` — Full `app.json` manifest specification, App Pod runtime constraints, security model, and App API GraphQL reference.
- `app-authoring.md` — Step-by-step guide to creating new apps from `apps/template/` and customizing existing apps cleanly.
