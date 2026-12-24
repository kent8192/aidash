# Finding, Building, Customizing, and Placing Apps

Tenant Apps come from **built-in apps** (shipped with Aidash, such as Collection View and Reports, needing no approval) and **Registry apps** (taken in from a Marketplace Listing or a file, or written or customized for the Tenant; validated automatically and approved per version).

**Approval & Serving boundary:** The Tenant Configurator can find, scaffold, customize, validate, register, request approval for, and place apps, **but it never chooses, switches, or rolls back an app's `serving_version`**. You may approve an app version you wrote with `catalog_review_approve`, as you may a Script tool, once its checks and tests pass. Leave an app from the Marketplace to a human approver, who reviews its Declared Effects in Approval Review. A person tries any version and puts it into service, so no colleague sees your work before that. Never publish an app to the Marketplace, or withdraw one, unless the administrator asks for it.

## What you can do

### `app_find` (read-only)

Search before authoring a new app. `apps` are built in or already in the Registry; `listings` are Marketplace Listings this Tenant can take in, each with its `listing` key, `app_id`, `version`, publisher and Declared Effects. Inspect each candidate's `app_id`, `source`, Declared Effects, `settings_schema`, `versions`, `serving_version`, and bundled Script tools (`<app>.<tool>@<version>`). A version's `listing.customizable` says whether an app from the Marketplace may be customized, and `upstream_update` names a newer version of the app a customized one came from.

### `app_scaffold` (read-only)

Return a ready-to-edit Tenant App package file map (`manifest` + `files`) for one of:

- **New app (`source: "template"`, default):** Copies the standard modular `apps/template/` layout (`server.ts`, `lib/{html,htmx,router,app_api,forms,format}.ts`, `api/`, `domain/`, `views/`, `routes/`, `static/`, `tests/`) with `app.json` and `static/index.html` pre-filled for your `slug`, `name`, `app_id`, and `version`.
- **Customize an existing app (`source: "existing"`, `from_app_id`, optional `from_version`):** Forks an existing built-in app (such as `aidash.reports` or `aidash.collection-view`) or an installed Tenant App version into a new derived `app_id` (or bumped `version`), returning its full source files plus `customized_from: "<from_app_id>@<from_version>"`. The original built-in or upstream version remains untouched so teams can compare or roll back safely. Built-in apps can always be customized; an app from the Marketplace only if its Listing allows it (`NOT_CUSTOMIZABLE` otherwise), and always under an `app_id` of its own.
- **Merge a newer original (`source: "upstream"`, `app_id`, optional `version`):** For a customized app with an `upstream_update`. Returns your files with everything only the original changed (`taken`), and lists the files both changed (`conflicts`, with the original's `base` and `upstream` text). Do this only when the administrator asks: nothing is merged by itself.

### `app_validate` (read-only)

Run the exact package validator (`validate_package_bundle` — same rules as `app-check`) plus modular template checks against `{ manifest, files }`. Returns `{ ok, manifest_digest, effective_effects, errors, warnings }`. Always run `app_validate` (and `deno test` in the Scratch Space) before calling `app_register`.

### `app_register` (writes Registry; approval required)

Validate and register a new or customized app version (`source: "marketplace"`, `approved: false`) in the Tenant Registry with its full `package_files`, `static/` assets, bundled Script tool sources, and `customized_from` as `app_scaffold` returned it. Later versions keep the lineage when you omit it. A customized app cannot be published to the Marketplace.

- Pass `request_approval_node` (and optional `reason`) to open a Catalog Approval Request immediately in the same step, or call `app_request` afterward.
- Updating an existing app creates a new immutable semantic version (for example `1.0.0` -> `1.1.0`); existing versions are never overwritten.

### `app_request` (writes Approval Request; approval required)

Open a Catalog Approval Request for an app version on a Node. For a Marketplace app, pass the `listing` key from `app_find` with its `app_id` and `version`: the version enters the Registry first. A recalled Listing cannot be taken in. Approval Review displays the unified Declared Effects of the app version and every bundled Script tool (`records:read`, `records:write`, `aidash:<kind>`, `notify`, `model:<name>`). Bundled tools cannot declare `external:<service>` or `agent:<name|policy>`.

### `app_place` (writes Placement; approval required)

Create, update, or remove an **App Placement** (a placed app with a stable origin under `/nodes/<node>/apps/<placement>/<path>`) in one Node (for Node administrators) or across the Tenant (for Tenant Administrators).

- `app_place` validates Placement `settings` against the app's `settings_schema` and returns structured validation errors when invalid.
- One app can be placed many times with different settings (for example, an invoice board and a CI summary as two Placements of Collection View).
- Settings never widen the app version's Declared Effects or approval scope, so updating settings needs no new approval.
- Who may open a Placement can be narrowed within its approval, never widened.

## Read next

- `app-spec.md` — Full `app.json` manifest specification, App Pod runtime constraints, security model, and App API GraphQL reference.
- `app-authoring.md` — Step-by-step guide to creating new apps from `apps/template/` and customizing existing apps cleanly.
