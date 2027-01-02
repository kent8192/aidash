---
status: deprecated
---

# A Card's team state has one writer

In the OCR benchmark, concurrent Readers of one Card kept failing to settle
([#1847](https://github.com/kent8192/aidash/issues/1847)). The rerun recorded
142 retries that reported a temporarily unavailable database, and
PostgreSQL logged refused locks on the Card's Thread row and on Run rows.
Twenty Runs had already declared `could_not`. Thirteen of them then
retried 120 times, and the last retry message replaced the Agent's reason
([#1848](https://github.com/kent8192/aidash/issues/1848)).

The Card's Thread row served four roles at once:

- it showed that the Card was open while a child Thread was created;
- it excluded Task writes from closing the Card;
- it serialized Journal writes from about thirty places;
- it was the parent key of new events.

A Run row also carried its lease heartbeat, its inbox order and its
terminal state. Ending or stopping work tried to lock every live Task and
Run of the scope at once without waiting, so the chance of success fell as
the team grew. [ADR 0220](../0220-local-transactions-have-one-owner-and-publish-events-at-commit.md)
changed how a writer reacts to contention. It did not change how many
writers need the same row or how large those sets get.

## One writer per Card

The right to change a Card's team state is a record of its own, separate
from the Card's Thread. Whoever holds it is the Card Writer. The Thread
answers only whether the Card exists and whether it is closed. Every other
change to the team state waits for the Card Writer's turn. It does not try
the Thread without waiting and fail.

A finishing Run does not settle its own held work. It fixes its Terminal
Cause, releases its worker and enters Settle Wait, leaving a Settle Request.
The Card Writer handles one request per transaction, in arrival order.
Within that transaction it ends the Run, ends the Task and settles the held
work, so [ADR 0216](../0216-return-held-work-before-failing-a-team.md) still
holds: held work is settled in the same commit as its holder's terminal
Task. Stops and cancellations inside a Card become requests too. They are
handled item by item, so no step needs the whole team at once.

A Run in Settle Wait is live. Its Task stays open, and the Card is not
Finished while it waits. Its Participant is not reported as ended, and its
work is not orphaned. It takes no new input. Its outgoing messages wait
until it ends. Wake-ups and Lease Recovery skip it, because no worker
should run it again.

## Authority and failure

A Settle Request records who asked and the authority generation they held.
The Card Writer checks that authority again from the request's original
intent, as ADR 0220 requires of any retry, and honours the
[Authority Change flag](../0121-an-authority-change-raises-a-flag-and-new-work-checks-it-at-its-entrance.md).
If the authority has been withdrawn, the held work becomes Orphaned Work.

A transient failure keeps the request and retries it with backoff and
jitter, and the operator is warned after a minute. Repeated failures that
retrying cannot fix end the Task with the Terminal Cause "Settle failed",
and the team fails as ADR 0216 describes. The request stays for diagnosis.

## Considered and rejected

- Ending the Run first and leaving the Task for later. Seven existing
  checks treat "no live Run" as "the work is over". Among them are the
  abandonment of Unassigned Tasks, Journal completion, seat liveness and
  the Conductor's blocker notice, so all of them would conclude too early.
- Splitting the database. The contention is inside one Card, and Cells
  already separate Cards.
- Keeping one Card row and acquiring every lock in a fixed order with owner
  retry. The Card would remain one mutex for the whole team, about thirty
  writers would need to know the order, and stop sets would still grow
  with the team.

## Consequences

People can see a Run whose Agent has finished while its Task is still
open. The Run's Current Wait says it is waiting for its Settle. The Card
Writer becomes the only place that ends a Card member's Task. A process
that holds the right to write releases it after a bounded batch and checks
again for requests that arrived meanwhile. For a Card's team state, this
decision replaces ADR 0220's rule to roll back on contention and acquire
the known set in order. That rule still governs other multi-row changes.
