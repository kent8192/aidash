# Aidash Data in the App API

Amended by [the 2026-12-30 amendment to ADR 0143](0143-the-only-brakes-on-agents-are-authority-consent-budgets-and-peoples-approvals.md#amendment-2026-12-30). Budget standing in the `spend` kind and Budget limits in the `settings` kind are retired.

Decided on 2026-12-16 and revised on 2026-12-19 in the grilling on systems a Tenant builds for itself (umbrella Issue #1654; #1866 decisions 1 to 19). The App API (#1655, ADR 0247) lets code read and write Records inside a Tenant's own Collections. Apps and scripts also need what Aidash itself keeps—Tasks and Cards waiting on a person, Runs and their outputs, Drive files and versions, members and approved Agents, Duties and their firings, a viewer's pending decisions, spend and Budgets, and allowlisted settings. Without a read-only entrance under the acting person's authority, every app would either copy Aidash data into Records or fail to render it.

## Decisions

- **Aidash data is read-only in the App API.** Changes go through operations that already carry approvals and audit records—asking an Agent, sending an event, or opening an Aidash screen (#1658). No App API mutation modifies Aidash data.
- **Eight read-only kinds define the surface.**
  - `tasks`: Tasks and Cards with status, assigned Agent, deadline, Kanban column computed identically to the Kanban (`CardState::column`), and `completedAt`, the time its settlement recorded, whoever may see the Run that ended it. `runsScript` tells the Tasks in which only a script ran: a Duty's Router or Watcher with the root Task that waits for it, and a called Script tool. Whoever counts finished work leaves them out.
  - `runs`: status, start and end, cost, and output references gated by current Read dependency visibility.
  - `drive`: files, Drive Versions, and metadata; file bytes stream through a separate endpoint.
  - `people`: for members, display name, avatar, Node role, and whether they are a Tenant Administrator; for approved Agents, name, version, and description. Never email addresses or External Identities.
  - `duties`: definition (name, Duty Triggers, enabled) and firings (time, outcome, started Task or Run). Never event payloads.
  - `decisions`: strictly the acting viewer's own pending Human Requests, Tool call and Sampling approvals, MCP Elicitations, Catalog Approval Requests, and Duties awaiting takeover. Returns kind, Card, wait duration, and link—never question text.
  - `spend`: spend and Budget standing within the reader's view.
  - `settings`: strict allowlist covering viewer display name/time zone/locale, Tenant and Node names and default time zones, and Budget limits within view. Never policies, credentials, Tenant Secrets, identity settings, Provider or Plan connections, Tenant or Node Instructions, or audit history.
- **Thread messages, Memory, audit history, and non-allowlisted settings are excluded.** Each needs its own disclosure rule before exposure.
- **Reads act strictly as the person the code acts for, within Placement scope.** A Viewer Token identifies the App Placement alongside the viewer and app version. A Node Placement reaches only its own Node; a Tenant Placement reaches the Nodes approved for it (for built-in apps, every Tenant-local Node the viewer can read, narrowable by Tenant Administrators). A Script tool's command has no Placement and reads its Run's Node, and other Tenant-local Nodes only through data flows approved for its exact version (ADR 0266). Placement settings are served from the App API rather than passed through the browser bridge so per-Placement scoping cannot be bypassed in the browser. A Run's outputs stay visible only while the reader may still read all of its Read dependencies.
- **A built-in app gets a key per person.** `me { appKey }` is derived from the App API signing key, the Tenant, the person and the app, not its version. With it an app seals what other readers of its Records must not learn. It is null for any other caller. A Script tool that a built-in app brought may also name a Placement of that app in `placementSettings(id)`, because its Run has none.
- **Only the Tenant's own local Nodes are readable.** Nodes of another Tenant reached through Federation are never read.
- **Unified Declared Effects govern apps and Script tools.** Both share one vocabulary: `records:read`, `records:write`, `aidash:<kind>`, `notify`, `events:emit`, `external:<service>`, `model:<name>`, and `agent:<name|policy>`. Approval Review shows them uniformly and the App API refuses undeclared calls. Code without a version of its own (an inline Router or Watcher) reads Records only.
- **The entire App API GraphQL schema is static and server-owned.** Both Records (ADR 0247) and Aidash data use fixed GraphQL types; neither `async_graphql::dynamic` nor `kent8192/reinhardt-web#6943` is needed. Top-level queries place `records` alongside the eight Aidash data kinds (`tasks`, `runs`, `drive`, `people`, `duties`, `decisions`, `spend`, `settings`), preventing Collection names from colliding with Aidash data kinds; `notify` sits at the top level.
- **`workReport(node)` gives the report of ADR 0253 Section 5.6.** It says how Tasks and their Runs stand, so an app must declare both `aidash:tasks` and `aidash:runs`; it is not a ninth kind. It names one Node, which must be within the Placement, and the audit, viewer checks and Run Read dependencies are those of the two kinds.
- **Paging, sizes, timeout, and search vocabulary match Records.** Queries reuse the ADR 0247 filter expression, explicit value types, `nulls_last` sorting, and default page limit of 100.
- **Drive content streams beside the GraphQL endpoint.** `GET /api/app/drive/content` shares the exact authentication, Declared Effects, Placement scope, audit, and Run Read dependency checks as `POST /api/app`, while streaming bytes from the BlobStore with HTTP `Range` support and no 16 MiB cap.
- **Additive evolution.** Fields may be added at any time. Removed fields are deprecated first and continue returning values for at least two minor releases while `app_check` warns callers.
- **Recorded Record Version links resolve as typed Aidash data fields.** `RecordVersion.run` and `RecordVersion.evidenceDriveVersions` resolve under declared effects and current access; a Record field never becomes a general reference into Aidash data.
- **Change notices stream lands with #1658.** Filtered pointer-only updates for declared kinds over `/_aidash/events` are delivered alongside App Pods in #1658.
- **`notify` reaches only the acting person's bell.** It accepts no recipient parameter, validates a relative dashboard link, stores the notice for the acting subject (`app_notifications`), and displays it in the dashboard notification bell.
- **Run reads record Read dependencies; Viewer Tokens do not.** Calls executed under a Run record dependencies in `app_run_reads` (and `authorization_run_reads` / `drive_run_reads`), re-checked whenever a reader views that Run's output. App Pod reads have no Run and record none.
- **Read Coalescing applies to allowed reads; denials record every time.** `app_read_audit` enforces partial unique indexes per `(tenant, policy_revision, viewer, app_version_id, kind, node)` for `allowed = true` (ADR 0116), while `allowed = false` denials insert unconditionally in an isolated transaction so caller rollback never drops them.
- **Independent verification and baseline gate.** #1866 verifies directly against `POST /api/app`, `GET /api/app/drive/content`, signed `aidash_app_` tokens, and the dashboard bell UI without waiting for #1658 or the #1659 baseline run (#1654 decision 28).

## Considered Options

- **A fixed identity for each app, the same for every viewer.** Rejected: a member's page would run with colleagues' authority, and #1654 decision 7 already accepts that two viewers see different rows.
- **Caller-declared types for Aidash data, as for Records.** Rejected (and caller-declared types for Records were also dropped on 2026-12-19): fixed server-owned types keep the whole schema static and remove the need for `kent8192/reinhardt-web#6943` and `async_graphql::dynamic`.
- **Reads without a declaration, or exempting apps from declaring `records:read` / `records:write`.** Rejected: a unified Declared Effects list makes Approval Review and server enforcement identical for apps and Script tools.
- **Splitting `aidash.records` and `aidash.aidash` at the SDK top level.** Rejected: keeping both alongside each other avoids Collection-name collisions while keeping the surface compact.
- **Serializing #1866 after #1657 so it can only be verified through Script tools.** Rejected: direct App API and dashboard bell verification keeps #1866 and #1657 parallel.
- **Writes to Aidash data from apps.** Rejected: Agents, events, and Aidash screens already carry approvals and records.
- **Drive content as base64 inside GraphQL.** Rejected: files above 16 MiB could not be read.
- **Email addresses and External Identities in `people`.** Rejected: more personal data would leave Aidash than a picker needs.
- **Event payloads in `duties`.** Rejected: they carry outside data as it arrived; notices stay pointer-only (#1656 decision 6).
- **A Collection Rule that makes a Record field point at a Task or a Run.** Rejected: it widens the reference rule of #1655 decision 4 beyond one Node's Records.
- **One audit row for every row an app reads.** Rejected: one screen would write hundreds, and they would not show that the person looked at a row.
- **Reading Federation Nodes.** Rejected: that needs the other Tenant's approval and policy.
- **An `indicators` kind for KGIs and KPIs.** Rejected: they are Records (#1868).
- **`notify` to any member.** Rejected: it would allow floods and messages in another person's name.

## Consequences

- `POST /api/app` and `GET /api/app/drive/content` authenticate browser OIDC sessions and signed `aidash_app_` scoped tokens (rejected on all other routes), providing the exact authorization path #1657 (Script tools) and #1658 (Viewer Tokens) plug into.
- Revoking a person's `node.read` immediately removes that Node's data and hides outputs of any Run whose `app_run_reads` recorded a read of that Node.
- `app_read_audit` coalesces repeated allowed reads within a policy revision while preserving every denial for security review.
- `settings` time zones currently default to `"UTC"` until #1867 (`feat/issue-1867-time-zones`) merges into the stack in #1868.
