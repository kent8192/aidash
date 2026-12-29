# Budgets

The Owner sets a monthly spending limit for the [Workspace](workspaces.md).
A Task can have a lower limit. A Task without its own limit still uses the
Workspace Budget. The same rules apply to work started by a [Duty](duties.md).

All Runs on the Task share its allowance. Adding a specialist, replacing a
participant, or recovering a Run leaves the remaining balance unchanged.
The Workspace also pays for the independent [Goal Judge](goals.md) and
for Dreaming. A Shared Workspace cannot draw on a Member's personal account.

## Reservations and charges

Before sending a model request, Aidash reserves the estimated maximum cost
against every applicable limit. It keeps enough room for Goal judgment.
If a limit prevents the request, paid work waits and releases idle Slots.
Reaching a limit never completes the Task.

Aidash settles the actual usage once against the original attempt. A late
receipt still counts after a Run ends or a Worker loses its lease. Unused
funds become available only when the outcome is known. Expiry of a
[Work Claim](shared-tasks.md#work-claims) cannot cancel a pending charge.

For example, if one Run sends a request and a second Run takes over the
work, the reservation stays with the first attempt. The charge appears
once when the receipt arrives. Read Workspace usage with
`GET /api/workspaces/{ws}/usage`.
