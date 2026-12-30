---
status: accepted
---

# Sharing and spending follow the Tenant and Workspace

A `Personal Tenant` belongs to one person. It cannot accept invitations
or be opened to other people, and its sole owner can create multiple
Workspaces inside it to separate files, Tasks and Memory by project. A
person who wants to collaborate starts or joins a `Shared Tenant`. Joining
one never shares the person's `Personal Tenant`, private files, Memory or
personal subscription OAuth credentials.

A `Shared Tenant` has three roles: `Tenant Owner` (at least one, owning
billing, role assignment and deletion), `Tenant Administrator` (managing
the Tenant Registry, [Tenant Configurator](0292-tenant-configurator-for-the-tenant-registry.md),
invitations and Workspaces) and `Tenant Member`. Each Workspace
in a `Shared Tenant` is either `Open` to all Tenant Members or
`Restricted` to explicitly added `Workspace Members`. Everyone with access
to a Workspace can read all its Tasks and Artifacts, including those
created before they joined. Require explicit acknowledgement of this
history when granting or accepting Workspace access. Reading a
`Restricted` Workspace's Tasks or Memory requires explicit Workspace
membership even for a `Tenant Administrator`, recorded in the membership
audit log.

Every Run on a Task uses the Tenant Registry's permitted Connections, and
its [spending](#spending) counts for the Task, the Workspace and the Tenant.
The same rule covers replacement Runs, work started by a Duty and Goal
judgment. Personal subscription OAuth credentials (ChatGPT Plan Connections
for internal Models and personal OAuth profiles for
[External Agents](0291-unified-agents-and-shared-context-over-acp.md))
can serve only Workspaces of that person's `Personal Tenant`. A `Shared
Tenant` uses shared API-key or Gateway Connections from its Tenant
Registry and never falls back to a member's personal account.

## Memory

Each Workspace has one Memory. Reusing an Agent, joining a Workspace
or running a Duty must never transfer Memory across that boundary.
A Shared Workspace can retain only information available to its members.
Private working files and credentials stay out.

A note derived from a shared item must disappear from use when the item
is deleted or withdrawn. Keep just the item's identity and version for
that purpose. Keep notes from independently removable items separate.
Reject a delayed write based on an item that is no longer available.
Invalidate affected index entries and cached copies before the next read.
An independent note written by a person needs no source link.

This replaces the scopes and source histories of ADRs 0196, 0242 and 0262. Do not build a graph of evidence, scores or competing facts for
each statement. Removing one note must leave unrelated notes intact.
The same rule applies whether a person or an Agent initiates the save.

### Automatic learning

Enable Dreaming by default in Workspaces of a `Personal Tenant`. In
Workspaces of a `Shared Tenant` it stays off until a `Tenant Owner` or
`Tenant Administrator` enables it for that Workspace. After a Task ends,
extract reusable knowledge using an internal Model from the Tenant
Registry and organize related notes within the same Workspace. Count the
model calls for the Workspace and the Tenant, and not for the completed
Task. Defer learning when no permitted model Connection is available.
A delay in learning cannot reopen a completed Task.

People can write, edit and delete notes. Check that the note and its input
are still current before saving a background result. A late write must not
undo a person's edit or resurrect a deleted note. Keep the minimum link
described above for derived notes. Organizing related notes must not
combine material with different withdrawal lifetimes into a single entry.

Retire confirmed and unconfirmed Memory states, promotion workflows,
verification history and ranking boosts. Learned, manually written and
edited notes have the same standing as suggestions. Agents access them only
through the explicit Memory Lookup tool, which rechecks Workspace access
and source withdrawal on each read. Exclude note contents, titles and index
summaries from automatic context at Run startup and recovery. Text claiming
verification cannot establish trust. A recalled note cannot change a Goal,
grant access or authorize an external action.

### Memory checks

1. Complete a Task in each kind of Workspace. Check the default in each,
   opt in as the Owner of the Shared Workspace and repeat. Verify that
   a shared Agent cannot recall the personal result there.
2. Save learned, manually written and edited notes, plus a note whose text
   claims verification. Start another Run and inspect the model input before
   and after recovery. No note or index summary appears until an explicit
   lookup returns them without priority or instruction privilege.
3. Withdraw one input while a summary is pending. Race another write with
   a person's correction and deletion. Check subsequent lookups, including
   cached results, and confirm that an unrelated manual note stays available.
4. Make every permitted model Connection unavailable before learning
   starts. Verify no dispatch, no change to the Task outcome and no fallback
   to another Workspace's account.

## Spending

A Tenant owns billing. Aidash sets no money limit on a Tenant, Workspace,
Task or Duty. It reserves no estimated cost before a model call and holds
nothing back for Goal judgment. A shared API key relies on the limit set
in the provider account. A personal subscription relies on the limits of
its plan. The
[2026-12-30 amendment to ADR 0143](0143-the-only-brakes-on-agents-are-authority-consent-budgets-and-peoples-approvals.md#amendment-2026-12-30)
records why the earlier money Budgets ended and which limits remain.

Write down an `Inference attempt` before each model call leaves. This
includes every metered request that an External Agent makes through the ACP
gateway. Settle the reported cost and token usage once against that original
attempt. A late receipt still counts after a replacement Run takes over, the
first Run retires or a Work Claim expires. A lost reply leaves the attempt
open for its receipt and authorizes no second dispatch.

Report monthly spending for each Tenant and Workspace, and spending for each
Task. Keep three kinds of calls apart:

- Metered calls with a known cost add to the amount spent.
- Calls included in a subscription are counted as included in the plan.
- Metered calls without a reported cost are counted as unknown. Never show
  an unknown price as zero.

## Examples

- An invited Member added to an `Open` or `Restricted` Workspace can open
  yesterday's Task and its published files in that Workspace, while
  another `Restricted` Workspace in the same Tenant stays unreadable.
- The same Member cannot open any Workspace in another person's `Personal
Tenant`.
- A replacement Agent continues a Task after the first one retires. The
  Task, Workspace and Tenant totals include the calls of both Runs. A late
  receipt for the first Run settles that Run's original attempt once.
