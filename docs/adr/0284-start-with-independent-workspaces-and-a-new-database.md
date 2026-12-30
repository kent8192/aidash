---
status: accepted
---

# Start with Tenant-owned Workspaces and a new database

Every Workspace belongs to one Tenant (`workspaces.tenant_id NOT NULL`).
A Tenant owns its Tenant Registry, parent Budget and membership, while
each Workspace isolates Tasks, Workspace files, Workspace Memory,
Collections, Duties and persisted Plugin data. First sign-in creates one
`Personal Tenant` and one default `Workspace`. People collaborate in a
`Shared Tenant` across one or more `Open` or `Restricted` Workspaces.

## Compatibility

The new release starts with an empty database and its own initial migration
history. It does not open, reset or import a previous database. Existing
installations and their files stay intact outside the new database.
The public interfaces can change together. Generate clients, examples and
contract checks from the new definitions.

Give the new installation a separate database and storage location.
Check the target before applying migrations or starting services. Refuse
an existing installation with a different schema history, even when a
deployment uses an old default database name. Verify that this refusal
leaves the old installation unchanged.

## Scope

Remove cross-deployment delegation, Node trees, hierarchical policy
evaluation and catalog approval workflows. Simplify administration to a
two-tier boundary of Tenant (shared Tenant Registry, roles, billing and
[Tenant Configurator](0292-tenant-configurator-for-the-tenant-registry.md))
and Workspace (execution, collaboration and Memory). Keep OIDC sign-in,
SSO, GCIP, billing, usage records, the Marketplace, KMS, secret protection
and isolated execution. Check Tenant and Workspace access wherever a
person or an Agent can read or change data.

Retire the installable web application platform, including its built-in
packages, templates, automatic placement, trials, publishing, dedicated
hosts and deployment configuration. This supersedes ADRs 0267 and 0268.
Remove the App API and its clients. Keep independent live previews,
other Marketplace packages and the product's own web client.

## Tenant and Workspace isolation

Enforce PostgreSQL row level security on every Tenant-owned table
(`tenant_isolation`) and every Workspace-owned table
(`workspace_isolation`) from the first migration. Force both policies for
table owners as well. Runtime roles must never bypass these policies.
Bind the authorized Tenant and Workspace to the current transaction,
including for background work. An absent, invalid or stale scope grants
no access. Reusing a pooled connection must not carry a previous
transaction's scope into the next one.

Compare the schema and installed policies against the expected table
classification (`TenantOwned`, `WorkspaceOwned` and
`GlobalIdentityOrSystem`). Reject missing policies, missing enforcement or
an unclassified table. Preserve access checks while replacing their old
scope. Verify isolation across Tenants and across sibling Workspaces in
the same Shared Tenant, including `Restricted` Workspaces whose Tasks and
Memory stay hidden from unjoined Tenant Administrators until an explicit,
audited membership join.

## Collections and scripts

Keep the versioned Records and Collection Rules of ADR 0247 inside a
Workspace. Retain standalone Script tools and the filtering and polling
used by [Duties](0290-duties-deliver-events-to-ordinary-tasks.md). None
of them requires an installed application or its runtime.

Move operations needed by those callers into the Workspace API. Narrow
the Script SDK to those operations and update its clients together.
Preserve read-only access to product data, expected-version checks
for Record updates and deduplication of retries. Keep the isolation
and limits on script effects from ADRs 0248 and 0266. Apply current
Workspace access and [Connection rules](0289-connections-and-plugins-use-workspace-access.md)
on each call. Remove placement and application-specific contracts.

Exercise a standalone script through the reduced SDK. Create a Record,
race two conditional edits and replay the accepted request. Verify one
new version, a visible conflict for the stale writer and isolation from
other Workspaces. Run a Duty filter and a poll without any installed
application. Check that no old endpoint or package is needed.

## Verification and history

Move deprecated and superseded decision records into
`docs/adr/deprecated/` while keeping their original four-digit numbers
reserved across both `docs/adr/` and `docs/adr/deprecated/`. Keep only
active decisions in `docs/adr/`. For a decision with surviving
requirements, identify which parts were superseded. The current glossary
and product documentation describe only the supported model.

Retain the regression cases that protect surviving behavior before
removing tests dedicated to retired features. Intermediate commits on the
isolated branch may fail to build. Integration requires a working build,
static checks, tests and an end-to-end run through the new entry point.
