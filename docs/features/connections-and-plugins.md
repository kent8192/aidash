# Connections and Plugins

A Connection specifies which accounts, destinations, and operations the
[Workspace](workspaces.md) Owner allows. The Egress gateway attaches
credentials and meters traffic. Revoking access cuts active connections.
An expired credential cannot cause a switch to another account.

Official package sources are available by default. Public research uses
dedicated search and browsing tools. Other hosts require the Owner's
permission. The same limits apply to commands, Scripts, browsers, and
MCP tools.

## Consent for one call

| Proposed operation                                                         | Decision                                             |
| -------------------------------------------------------------------------- | ---------------------------------------------------- |
| A known read within scope that discloses no new private data               | Allow the read.                                      |
| A change, new disclosure of private data, or uncertain effect within scope | Ask the Requester or Owner for consent.              |
| An operation outside the allowed scope                                     | Deny the operation. Consent cannot extend the scope. |

Consent binds the exact Connection, operation, target, and arguments.
Changing the destination or arguments invalidates the decision. Aidash
checks access again when work resumes. Only a tool that can enforce the
decision can send the call. A tool's `readOnlyHint` alone cannot establish
a safe read. Aidash checks the tool contract against its verified schema.

The Owner can grant [a Duty limited advance consent](duties.md#advance-consent).

## External Operations

Aidash reserves one External Operation before dispatch. The Workspace,
Task, initiating request or Duty event, Connection, operation, and target
identify the action. Two Runs responding to the same event find the same
record. The record binds the exact arguments and consent. Conflicting
arguments require a decision before either payload can be sent. An
intentional repeat needs a separate explicit request.

Only the Run with dispatch authority can send. A takeover revokes the
previous execution generation's Egress access, including active streams.
A late receipt can still settle the original [charge](budgets.md) once.

For example, a service might post a notification and lose the response.
The next Run checks the original record and receipts. If authorized, it
can query the service. It may retry only after evidence establishes that
the first request was never sent and current access and consent still hold.

If the outcome remains unknown, a person can attach a verifiable receipt
to that operation or stop dependent work. A report that the notification
never arrived, a timeout, or an empty search cannot authorize a resend.
The reservation stays open until reconciliation. Unrelated work continues.

## Testing and enabling a Plugin

A Plugin packages [Skills](skills-first-agents.md) and MCP servers. An
Agent version pins the Plugin version and dependencies. The Marketplace,
GitHub, and an immutable [Artifact](scratch-spaces.md) are valid sources.
All three use the same validation and isolation rules.

For an Artifact source, the `source` field identifies the exact version.

```json
{
  "kind": "artifact",
  "artifact_id": "f3deea1f-e15b-4461-9018-81cd04cb56be",
  "version": 4
}
```

`POST /api/workspaces/{ws}/plugins/{id}/test` tests the pinned package
in isolation without publishing it externally. The check loads the
package, checks required Skills, connects to local or remote MCP servers,
and invokes required tools. Skipping a required component fails the
workflow check even if the package loads.

A person must save and enable the Plugin before other Runs can use it.
Neither a successful test nor an accepted Task result enables it.
Enabling a Plugin gives it no additional access.

## Plugin data

Working data stays private to the Run and Plugin. Each Plugin can opt in
to storage scoped to the Workspace, Agent, and Plugin. A save includes
`expected_version`. If two Runs start with the same version, the second
save reports a conflict. A Scratch Space checkpoint never publishes or
overwrites the saved data.
