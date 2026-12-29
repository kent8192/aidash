---
status: accepted
---

# Connections and Plugins use Workspace access

An Agent can add expertise during a Task. Installing or testing a package
must never give its code additional access to data, credentials or services.

## Connections

The Owner configures allowed destinations, accounts and operations once
per Workspace. The Egress gateway attaches credentials, meters traffic
and enforces revocation, including on active connections. Preserve the
in-flight stop and accounting guarantees of ADR 0112. Do not silently
substitute another account on expiry or failure.

Allow official package sources by default. Use dedicated search and
browsing tools for public research. Other hosts require the Owner's
permission. An opaque connection to a host cannot establish which
operation took place. Route operations requiring consent through a
tool that can enforce it. Apply the same boundaries to scripts, commands,
browsers and MCP tools.

- Allow known reads within the permitted scope that disclose no new
  private data. A tool's own declaration alone cannot establish that.
- For an external change, new disclosure of private data or an operation
  with uncertain effects, require consent from the Requester or Owner.
  Bind it to the exact Connection, operation, target and arguments.
  Recheck them and current access on resumption.
- Deny operations outside the allowed scope. An approval cannot expand it.

A [Duty](0287-duties-deliver-events-to-ordinary-tasks.md) can have limited
advance consent for a recurring operation. Keep the exact-call protection
of ADR 0075. Retire general approval modes, chains of approvers and
automated approval judges. If an outcome is uncertain, follow the
[recovery rules](0283-work-claims-have-bounded-ownership.md) before retrying.

## Plugins

A Plugin packages Skills and MCP servers. Skills also work independently.
MCP supplies tools through a local process or a remote connection. An
Agent version pins the exact Plugin version and dependencies. Keep the
isolation and package checks of ADRs 0072 and 0073.

Accept an immutable Artifact version as a Plugin source alongside GitHub
and the Marketplace. Apply the same validation and pinning to each.
Test the submitted version in isolation without external publication.
Show skipped components and verify required Skills and tools actually
work. Retire human and external certification badges for Plugins, tools
and metrics. Retain only observed validation and test outcomes. Neither
an endorsement, a Marketplace entry nor a passing Goal judgment enables
a Plugin or grants privileges. A person explicitly saves and enables it.

Keep working data private to the Run and Plugin. Persistence is opt-in
per Plugin. For persisted data, scope the saved version to the Workspace,
Agent and Plugin. Check the version at write time. If two Runs started
from the same version, surface a conflict instead of silently overwriting
the first save. A Scratch Space checkpoint never publishes Plugin data.

## Checks

1. Change the target or arguments while consent is pending. The original
   decision cannot authorize the changed request. Revoke a Connection
   during transfer and verify the stream stops and usage settles once.
2. Load a generated Plugin directly from a pinned Artifact. A skipped
   required component fails the workflow check even if loading succeeded.
   A second Agent cannot start using the Plugin merely because it passed.
3. Race two saves, recover one Run and repeat from a different Workspace.
   Verify conflict handling, isolation and that persistence stays opt-in.
