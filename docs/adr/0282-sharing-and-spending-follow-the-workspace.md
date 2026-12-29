---
status: accepted
---

# Sharing and spending follow the Workspace

A Personal Workspace belongs to one person. It cannot accept invitations
or be opened to other people. A person who wants to collaborate starts
or joins a Shared Workspace. Joining one never shares the person's
private files, memory or ChatGPT plan connection.

In a Shared Workspace, everyone can read all Tasks and Artifacts,
including those created before they joined. Tell the Owner and the
invitee about this history before they complete an invitation. Use a
separate Workspace when the audience changes.

Both the Owner and Members can create and run Tasks, work with files,
and use Agents and Skills. Only the Owner manages membership, service
connections, credentials and spending limits, transfers ownership and
deletes the Workspace. Using a connection does not expose its credentials.

Every Run on a shared Task draws on the Workspace's connections and
Budget. This includes replacement Runs, work started by a Duty and
Goal judgment. A person's ChatGPT plan connection can only serve that
person's Personal Workspace. Unavailable Workspace credentials never
cause a silent switch to a Member's account.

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

Enable Dreaming by default in a Personal Workspace. In a Shared Workspace
it stays off until the Owner enables it. After a Task ends, extract reusable
knowledge and organize related notes within the same Workspace. Reserve
and settle model costs against the Workspace Budget. Defer learning when
funds or a permitted model connection are unavailable. A delay in learning
cannot reopen a completed Task.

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

The Workspace has a monthly Budget. A Task may have a lower spending
limit. A Task without its own limit still draws on the Workspace Budget.
All of its Runs share the allowance. Adding or replacing an Agent
does not increase it.

Reserve the estimated maximum cost before a model dispatch against both
applicable limits, retaining room for Goal judgment. Settle against actual
usage under the original attempt, even if a receipt arrives after a Run
has ended. Only release unused reservations when the outcome is known.
A Work Claim expiring cannot clear a pending charge. Stop new paid work
when the applicable limit is reached and release idle Slots. Spending
the allowance cannot establish success.

## Examples

- An invited Member can open yesterday's Task and its published files.
- The same Member cannot open the Owner's Personal Workspace.
- A replacement Agent can continue a Task without obtaining a fresh
  spending allowance. The Workspace pays for both Runs.
