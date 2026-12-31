# Recover Workspace Memory

Use this procedure after an interrupted write, an index rebuild, or a
restore of the [Workspace database](database.md). Keep a restored system
isolated until you have reconciled access, edits, deletions, and source
withdrawals with current records. Never serve a stale copy to recover
availability.

Compare the notes by hand. Aidash defines a ledger outside the database that
would refuse a note deleted or withdrawn after the backup, but no process
writes it or asks it yet ([#2848](https://github.com/kent8192/aidash/issues/2848)). Nothing schedules a copy of it.

## Restore the read path

1. Check the Workspace ID on each restored note. Exclude deleted notes.
   For a derived note, check the linked item's ID and version against
   the live source. Withhold the note if the item has been withdrawn or
   its availability cannot be established.
2. Invalidate affected search entries and cached results before the next
   read. Rebuild from current notes. Keep items with independent withdrawal
   lifetimes separate. A manual note can stand alone.
3. Start a Run and recover it. Before an explicit `memory_lookup`, check
   that the model input contains no notes, titles, or index summaries.
   After lookup, check access and source availability again.
4. Withdraw one input. Retry the lookup before rebuilding the index.
   Its derived note must disappear immediately. An unrelated manual note
   must remain available. Repeat from another Workspace and check that
   the same Agent cannot recall either note there.

## Resume Dreaming

Check the Owner's setting. Dreaming starts enabled in a Personal Workspace
and disabled in a Shared Workspace. Require a permitted model Connection. If
none is available, defer the work. Keep the completed Task closed.

Before committing each result, check the prior revision, deletion state,
and source availability. Discard a delayed result if a person edited or
deleted its input. Never combine notes that depend on different source
versions. Manually written, edited, and learned notes have equal standing
as suggestions. Their contents cannot change a Goal or authorize an action.

[ADR 0285](../adr/0285-sharing-and-spending-follow-the-workspace.md)
defines these checks. Read the earlier procedure with
`git show 2f19e3c4eea:docs/operations/home-ledger-recovery.md`.
