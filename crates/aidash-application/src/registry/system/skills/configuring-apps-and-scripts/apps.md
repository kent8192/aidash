# Finding, Requesting, and Placing Apps

Tenant Apps come from two sources: **built-in apps** (shipped with Aidash, such as Collection view and Reports, needing no approval) and **Marketplace apps** (published Listings checked automatically and approved per version). The Tenant Configurator does not author, preview, register, activate, or choose a Serving Version for apps; publishers and approvers handle those lifecycles.

## Tools

### `app_find`

Search available built-in and Marketplace apps before creating custom workflows. Inspect each candidate's Declared Effects, settings JSON Schema, and bundled Script tools (`<app>.<tool>@<version>`).

### `app_request`

Import a Marketplace app into the Tenant's Registry and open a Catalog Approval Request for its exact version. Approval Review displays the unified Declared Effects of the app version and every bundled Script tool (`records:read`, `records:write`, `aidash:<kind>`, `notify`, `model:<name>`). Bundled tools cannot declare `external:<service>` or `agent:<name|policy>`.

After a Marketplace app is approved by an approver, the approver selects its Serving Version on the app's administration page. Returning to an earlier approved version keeps data intact because Record updates use RFC 7396 JSON Merge Patch. Withdrawing approval stops serving within 60 seconds with no automatic fallback.

### `app_place`

Create, update, or remove an **App Placement** (a placed app with a stable origin under `/nodes/<node>/apps/<placement>/<path>`) in one Node (for Node administrators) or across the Tenant (for Tenant Administrators).

- `app_place` validates the Placement's settings against the app package's JSON Schema and returns validation errors when invalid.
- One app can be placed many times (for example, an invoice board and a CI summary as two Placements of Collection view).
- Settings never widen the app version's Declared Effects or approval scope, so updating settings needs no new approval. Each change records who made it.
- Who may open a Placement can be narrowed within its approval, never widened.

## Security and data model reminders

- Every request from a framed app carries a short-lived **Viewer Token** scoped to the viewer, app version, and App Placement. The App Server reads Placement settings live from the App API rather than trusting browser messages.
- GET and HEAD requests receive a read-only Viewer Token; writes require POST/PUT/PATCH/DELETE from the app's own origin.
- Apps call only their own bundled Script tools, never Tenant-authored Script tools.
- When an app triggers an Agent from a screen, prefer `aidash.agent.start` so the work runs as a Card on the viewer's Kanban and notifies the screen on completion.
