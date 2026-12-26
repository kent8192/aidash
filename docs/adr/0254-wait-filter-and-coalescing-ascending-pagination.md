# Waiting Runs drain matching activations in ascending pages

Decided on 2026-12-20 for #2014 and #2008.

## Context

Scheduling and delivery disagreed about which inputs and Task changes end a wait.
Taking the newest 32 changes also advanced past older Duty events that ADR 0214
requires us to account for. A count could not recover those events.

## Decision

Derive one WaitFilter from recovery. A saved continuation takes precedence,
then a team wait, a single handoff and finally Thread activity. Team and handoff
waits select terminal changes of their Tasks. All modes include deliverable
Duty events and Context Interventions from any Task. Scheduling and delivery
share one query compiler. The domain classifies input keys for both replay and
SQL, with literal prefixes. Only authorized tool results can install a wait.

Freeze the upper generation and read forward. Stop before a new entry would
exceed 32. Keep only the last ordinary change per Task inside that page, in
generation order. Each intervention and Duty delivery occupies its own entry.
Only the latest activation matching the current terminal record can carry its
completion details.

Save the filter, cursor and upper generation with the pending wait while more
pages remain. Only those states require the wait_continuation capability. Save
each page before resuming inference and retain its changes on input correction.
The wait result reports has_more in place of dropped_changes.

## Considered options

A newest-first window loses older deliveries. Coalescing across the whole
snapshot before cutting a page can move a Task past an intervening Duty.
An open-ended drain can starve inference under continuous arrivals.

## Consequences

A backlog can require several worker activations. The same Task can appear on
successive pages. New arrivals beyond the bound remain for the next wait.
Older Runs need no migration. Workers without continuation support cannot
lease a partially drained Run.
