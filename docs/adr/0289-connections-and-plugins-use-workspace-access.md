---
status: accepted
---

# Connections and Plugins belong to the Tenant Registry and enforce Workspace access

An Agent can add expertise during a Task. Installing or testing a package
must never give its code additional access to data, credentials or services.

## Tenant Registry and Connections

A Tenant owns one `Tenant Registry` containing `Models`, `Skills`,
`Agents`, `Plugins`, `Script tools`, `Connections` and `Tenant secrets`.
`Tenant Owners` and `Tenant Administrators` configure allowed destinations,
accounts and operations on each `Connection` in the Tenant Registry,
either directly or through the [Tenant Configurator](0292-tenant-configurator-for-the-tenant-registry.md).
Each `Connection` allows either all Workspaces in the Tenant (default) or
an explicit allowlist of Workspaces in that Tenant. The Egress gateway
attaches credentials, meters traffic and enforces revocation and Workspace
allowlists, including on active connections. Preserve the in-flight stop
and accounting guarantees of ADR 0112. Do not silently substitute another
account on expiry or failure.

Allow official package sources by default. Use dedicated search and
browsing tools for public research. Other hosts require the Owner's
permission. An opaque connection to a host cannot establish which
operation took place. Route operations requiring consent through a
tool that can enforce it. Apply the same boundaries to scripts, commands,
browsers and MCP tools.

- Allow known reads within the permitted scope that disclose no new
  private data. A tool's own declaration alone cannot establish that.
- For an external change, new disclosure of private data or an operation
  with uncertain effects, require consent from the Requester, `Tenant
Owner` or `Tenant Administrator` with access to the Workspace. Bind it
  to the exact Connection, operation, target and arguments. Recheck them
  and current Tenant and Workspace access on resumption.
- Deny operations outside the allowed scope. An approval cannot expand it.

A [Duty](0290-duties-deliver-events-to-ordinary-tasks.md) can have limited
advance consent for a recurring operation. Keep the exact-call protection
of ADR 0075. Retire general approval modes, chains of approvers and
automated approval judges. If an outcome is uncertain, follow the
[recovery rules](0286-work-claims-have-bounded-ownership.md) before retrying.

## Plugins

A Plugin is an Agent Plugins 1.0.0 package of Skills and MCP servers.
Skills also work independently. MCP supplies tools through a local process
or a remote connection. An Agent version in the Tenant Registry pins the
exact Plugin version and dependencies. Keep the isolation and package
checks of ADRs 0072 and 0073.

Accept an immutable Artifact version as a Plugin source alongside GitHub
and the Marketplace. When a `Tenant Owner` or `Tenant Administrator` saves
an Artifact-sourced Plugin into the Tenant Registry, copy and seal the
validated immutable package bytes into the Tenant Registry so sibling
Workspaces use the pinned Plugin without gaining read access to the
originating Workspace's Task or Artifact history. A Plugin that the
[Tenant Configurator](0292-tenant-configurator-for-the-tenant-registry.md)
wrote has the source `authored`, which names nothing but the digest of its
own files; the Registry keeps the files. Apply the same validation and
pinning to all four sources. Test the submitted version in isolation
without external publication. Show skipped components and verify required
Skills and tools actually work. Retire human and external certification
badges for Plugins, tools and metrics. Retain only observed validation and
test outcomes. Neither an endorsement, a Marketplace entry nor a passing
Goal judgment enables a Plugin or grants privileges. An authorized
administrator explicitly saves and enables it in the Tenant Registry.

Keep working data private to the Run and Plugin. Persistence is opt-in
per Plugin. For persisted data, scope the saved version to the Workspace,
Agent and Plugin (`(workspace_id, agent_id, plugin_id)`), never across
Workspaces. Check the version at write time. If two Runs started from the
same version, surface a conflict instead of silently overwriting the first
save. A Scratch Space checkpoint never publishes Plugin data.

## Checks

1. Change the target or arguments while consent is pending. The original
   decision cannot authorize the changed request. Revoke a Connection
   during transfer and verify the stream stops and usage settles once.
2. Load a generated Plugin directly from a pinned Artifact. A skipped
   required component fails the workflow check even if loading succeeded.
   A second Agent cannot start using the Plugin merely because it passed.
3. Race two saves, recover one Run and repeat from a different Workspace.
   Verify conflict handling, isolation and that persistence stays opt-in.
