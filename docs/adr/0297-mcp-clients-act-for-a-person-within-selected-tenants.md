---
status: accepted
---

# MCP clients act for a person within selected Tenants

Supersedes [ADR 0165](deprecated/0165-an-outside-harness-may-answer-approvals-and-questions-in-its-persons-name-with-a-fixed-notice.md)
and [ADR 0166](deprecated/0166-mcp-is-served-on-the-deployment-and-its-tokens-come-from-the-offerings-sign-in-authority.md).
Integrates with [ADR 0284](0284-start-with-independent-workspaces-and-a-new-database.md),
[ADR 0285](0285-sharing-and-spending-follow-the-workspace.md),
[ADR 0289](0289-connections-and-plugins-use-workspace-access.md),
and [ADR 0291](0291-unified-agents-and-shared-context-over-acp.md).

A person who uses an external MCP client such as Claude Code, Codex, or `aidash-connect acp` needs to start and follow Shared Tasks, inspect results, work with Workspace files, Workspace Memory, Collections, and Duty drafts, and answer execution prompts from their editor. One Identity can belong to a Personal Tenant and several Shared Tenants at once. Untrusted external machines must not hold Shared Task Work Claims or bypass Workspace isolation and Egress accounting.

## Decisions

### 1. Single `/mcp` entrance and Offering-owned OAuth sign-in

Expose one Streamable HTTP MCP entrance at `/mcp` on each Deployment (`POST /mcp`, `GET /mcp`, and `DELETE /mcp`) for MCP `2026-07-28` and `2025-11-25`. Store `Mcp-Session-Id` negotiation state in PostgreSQL and wake waiting calls over Core NATS so stateless `aidash-server` replicas handle requests across scale-out and rolling restarts.

- **Offering sign-in authority.** On Dedicated and Self-hosted Deployments, `aidash-server` runs the OAuth authorization server (`/.well-known/oauth-authorization-server`, `/.well-known/oauth-protected-resource`, `/.well-known/oauth-protected-resource/mcp`, `/oauth/authorize`, `/oauth/consent`, `/oauth/token`, and `/oauth/revoke`). It authenticates the browser through the configured OIDC or GCIP session. On Cloud, the shared Authentication Server issues tokens, `/.well-known/oauth-protected-resource` points to that issuer, and `aidash-server` returns `404` on `/oauth/*`.
- **Client registration and token bounds.** Clients register only through HTTPS Client ID Metadata Documents fetched under the Keyless public-origin rule (5 seconds, 64 KiB maximum, no redirects, and RFC 8252 loopback port matching). Access tokens carry the `aidash_mcp_` prefix with a 5-minute default lifetime, and every non-`/mcp` route rejects them. Refresh tokens carry the `aidash_mcpr_` prefix with 30-day idle and 90-day absolute default lifetimes, and rotate in families with a 60-second unused-successor replay window. Logging out on all devices or failing an identity validity check ends the person's MCP sign-ins.

### 2. Per-session Tenant allowlist and Shared Tenant switch

Scope each MCP client sign-in to a non-empty set of Tenants that the person selects during `/oauth/consent`:

- **Visible Tenants only.** `/oauth/consent` lists only the Tenants that the signed-in Identity currently belongs to. The person must select at least one Tenant to grant access. Aidash does not add Tenants that the person creates or joins later.
- **Per-session storage and editing.** Store the selected Tenant set on each MCP sign-in session rather than per `client_id`. Separate machines that run the same client can hold distinct Tenant grants and be revoked independently. In the dashboard account menu, the person lists active MCP client sessions (`GET /api/mcp-clients`), updates a session's selected Tenants to a non-empty subset of their accessible Tenants (`PATCH /api/mcp-clients/{id}`), or revokes a session (`DELETE /api/mcp-clients/{id}`).
- **Shared Tenant administrator switch.** Each `Shared Tenant` has an `mcp_clients_enabled` setting (default `true`) that a `Tenant Owner` or `Tenant Administrator` can change. Setting `mcp_clients_enabled` to `false` disables selection of that Tenant on `/oauth/consent` and immediately blocks `/mcp` access to that Tenant for existing sessions without revoking the sessions. If every selected Tenant of a session becomes inaccessible or disabled, the session remains valid and sees zero accessible Workspaces until access returns or the person revokes it.

### 3. Person-only authority and Workspace capability boundary

An MCP client acts strictly as the signed-in person within the session's permitted Tenants. It never joins a Task as a `Participant`, never acquires a `Work Claim`, and never submits a `Completion Candidate`. Running external agent software as a peer `Participant` or `GoalJudge` uses `External Agent` ACP Pods ([ADR 0291](0291-unified-agents-and-shared-context-over-acp.md)).

- **Joined Workspaces only.** Every `/mcp` operation rechecks live Tenant membership, `mcp_clients_enabled`, and Workspace membership. Unjoined `Restricted` Workspaces remain hidden, even from a `Tenant Administrator`. Joining a `Restricted` Workspace requires acknowledging historical Task and Artifact exposure in the dashboard. When a session has access to one joined Workspace across all permitted Tenants, Workspace-scoped tools use that Workspace when `workspace_id` is omitted. When two or more joined Workspaces are accessible, omitting `workspace_id` returns the candidate Workspaces and requires an explicit choice.
- **Exposed Workspace operations.** `/mcp` exposes these operations within permitted joined Workspaces:
  - Discovering permitted Workspaces and usable Agents.
  - Listing, reading, and uploading Workspace input files (up to 256 KiB per call).
  - Listing, reading, starting, waiting on (up to 45 seconds or as an MCP task), and stopping Shared Tasks, plus `Goal revision`, limit continuation, `Task proposal` decisions, and per-Run stop or redo.
  - Reading and posting Task conversation and `Board` Messages without reopening ended Tasks.
  - Listing and reading published `Artifacts` and adopted `Deliverables`.
  - Reading `Run Activity` and Workspace or Task `Spending`.
  - Reading, searching, creating, editing, and deleting `Workspace Memory` notes.
  - Reading and writing `Collections`, `Collection Rules`, and versioned `Records`.
  - Listing, reading, creating `Draft` `Duties`, and stopping `Duties`.
    Tool outputs stay within 16 KiB with continuation cursors. Lists page by 50. `initialize` returns fixed English `instructions` within 2,000 characters.
- **Dashboard-only operations.** `/mcp` never exposes the `Tenant Configurator`, Tenant Registry or secret management, `Improvement` or `RegistryProposal` approvals, `Connection` reconnection, `Duty` enablement (including webhook signing secrets), `Duty` takeover, `Advance consent` grants, or `Payload conflict` and `Unknown outcome` reconciliation (`PickCall`, `AttachReceipt`, and dependent-work `Stop`).

### 4. Fixed-notice proxy answers and client provenance

An MCP client's model calls tools in the signed-in person's name. Within Tasks the person is authorized to answer, it may respond to three execution prompts: `Exact-call consent` (`Approve` or `Deny` for one bound call), `Participant` Run questions, and `Goal judge` `NeedsHuman` questions (`Information` or `Preference`, after which the `Goal judge` still evaluates completion).

- **Human dialog first, fixed English notice on tools.** When the client negotiated MCP elicitation support, Aidash sends `elicitation/create` to ask the person in the client's dialog first. Tool results that inspect or answer pending prompts always include the fixed non-configurable English notice warning the model that Aidash records the answer in the signed-in person's name and instructing it to ask the person or decline when unsure.
- **Audited provenance.** Aidash records the MCP client's name and `client_id` on Tasks started, Messages posted, and `Exact-call consent` decisions made through `/mcp`. For `Exact-call consent` decisions and question-answering Messages, Aidash also records whether the answer came from the client's elicitation dialog (`human_dialog`) or a model tool call (`model_tool`), and displays this provenance in the dashboard.

## Considered Options

- **Let an MCP client join a Shared Task as a `Participant`.** Rejected. An unisolated external workstation bypasses gVisor sandboxing, Scratch checkpoint recovery, and Egress gateway metering. Peer agent execution runs inside `External Agent` ACP Pods under ADR 0291.
- **Unrestricted Identity-wide `/mcp` tokens or per-Workspace `/mcp` URLs.** Rejected. An unrestricted token exposes every Shared Tenant to a personal editor tool, while per-Workspace URLs force re-registering the client whenever a Workspace is created. A single `/mcp` URL with a per-session Tenant allowlist matches GitHub's organization grant model.
- **Expose `Duty` enablement, `Advance consent`, or `Unknown outcome` reconciliation over `/mcp`.** Rejected. Webhook signing secrets, standing grants, and duplicate-effect recovery require direct human verification in the dashboard.

## Consequences

- Dedicated and Self-hosted Deployments serve `/mcp` and its OAuth authorization server directly across both OIDC and GCIP browser sessions.
- Every `/mcp` action leaves an auditable client trail on Tasks, Messages, and Consents without relaxing Tenant or `Restricted` Workspace boundaries.

## Checks

1. Sign two sessions of the same CIMD `client_id` in through `/oauth/consent` (one under OIDC and one under GCIP), granting different Tenant subsets. Verify `aidash_mcp_` rejection on `/api/*`, independent `PATCH` and `DELETE` on `/api/mcp-clients/{id}`, immediate cutoff when a `Shared Tenant` administrator sets `mcp_clients_enabled = false`, and hidden unjoined `Restricted` Workspaces.
2. Connect an MCP client to `/mcp`, read `initialize.instructions`, upload an input file, start a Shared Task, wait across a Core NATS wakeup, answer an `Exact-call consent` and a question (both via `elicitation/create` and via tool call with the fixed notice), read the adopted `Deliverable`, and exercise `Workspace Memory`, `Collections`, and `Duty` drafting while confirming `Duty` enablement and `Tenant Configurator` remain unreachable.
3. Inspect the resulting Task, Messages, and Consent in the dashboard and verify `via <client_name>` provenance together with `human_dialog` versus `model_tool` attribution.
