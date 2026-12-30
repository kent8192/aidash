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
the Tenant Registry, [Tenant Configurator](0289-tenant-configurator-for-the-tenant-registry.md),
invitations, Workspaces and Budgets) and `Tenant Member`. Each Workspace
in a `Shared Tenant` is either `Open` to all Tenant Members or
`Restricted` to explicitly added `Workspace Members`. Everyone with access
to a Workspace can read all its Tasks and Artifacts, including those
created before they joined. Require explicit acknowledgement of this
history when granting or accepting Workspace access. Reading a
`Restricted` Workspace's Tasks or Memory requires explicit Workspace
membership even for a `Tenant Administrator`, recorded in the membership
audit log.

Every Run on a Task draws on the Tenant Registry's permitted Connections
and the applicable Budgets (`Task <= Workspace <= Tenant`). This includes
replacement Runs, work started by a Duty and Goal judgment. Personal
subscription OAuth credentials (ChatGPT Plan Connections for internal
Models and personal OAuth profiles for [External Agents](0288-unified-agents-and-shared-context-over-acp.md))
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
Registry and organize related notes within the same Workspace. Reserve
and settle model costs against the applicable Workspace and Tenant
Budgets. Defer learning when funds or a permitted model Connection are
unavailable. A delay in learning cannot reopen a completed Task.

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
4. Exhaust the Workspace Budget before learning starts. Verify no paid
   dispatch, no change to the Task outcome and no fallback to another
   Workspace's account.

## Spending

A Tenant has a monthly `Tenant Budget` and owns billing. A Workspace may
set an optional lower monthly `Workspace Budget`, and a Task may set an
optional lower `Task Budget`. A Task or Workspace without its own sub-limit
still draws on the enclosing Budgets. All Runs of a Task share the
applicable allowances. Adding or replacing an Agent does not increase them.

Reserve the estimated maximum cost before a paid model dispatch or metered
ACP gateway turn against all applicable limits (`Task`, `Workspace` and
`Tenant`), retaining room for Goal judgment. Settle against actual usage
under the original attempt, even if a receipt arrives after a Run has
ended. Only release unused reservations when the outcome is known. A Work
Claim expiring cannot clear a pending charge. Stop new paid work when any
applicable limit is reached and release idle Slots. Spending the allowance
cannot establish success.

## Examples

- An invited Member added to an `Open` or `Restricted` Workspace can open
  yesterday's Task and its published files in that Workspace, while
  another `Restricted` Workspace in the same Tenant stays unreadable.
- The same Member cannot open any Workspace in another person's `Personal
Tenant`.
- A replacement Agent can continue a Task without obtaining a fresh
  spending allowance. The Workspace and Tenant Budgets account for both Runs.
