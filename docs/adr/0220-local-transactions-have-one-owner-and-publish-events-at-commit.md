---
status: accepted
---

# Local transactions have one owner and publish events at commit

The likely cycle in the OCR rig began with a Tool holding a Subnode
while waiting for placement on another connection.
The placement waited for a Scratch Space held by the Work Queue writer that
needed the Subnode. PostgreSQL could see only two of those three waits.
The writer also held the event sequence lock, so unrelated work stalled for
about five minutes ([#1746](https://github.com/kent8192/aidash/issues/1746)).
An earlier [Queue incident](https://github.com/kent8192/aidash/issues/1673)
showed that writers can also take a Run and the event sequence in opposite
orders.

## One owner per local change

Group only the records that must become visible together. For example,
a page assigned to two Readers needs both delivery records and its dispatch
record in one commit. A completed page stays complete if starting the next
page fails. Keep external calls outside these updates. Persist enough
information to resume each independent step after a crash.

One caller owns each local database transaction through commit or rollback.
Callees borrow that transaction. The owner retries an aborted change from
its original intent and checks current authority and state again. A retry
preserves earlier commits. If the owner discovers an earlier resource
after locking a later one, try it immediately on the same connection.
On contention, roll back the attempt and acquire the known set in order.
If a call's outcome is unknown, follow the
[Tool replay rules](0106-tool-calls-are-failed-or-uncertain-and-an-idempotent-declaration-makes-a-call-replay-safe.md).
A database retry alone never authorizes a second external effect.

Opening another transaction while holding the first requires an explicit
protocol. Independent audit writes, concurrent calls under a Tool Batch
and operations across Cells each need their own reason, connection budget
and release path. An inner operation cannot wait on a resource whose
release depends on the outer operation completing. Keep the coordinated
commit and recovery rules of an Atomic Transaction across Nodes.

## Contention and uncertain outcomes

A sweep can pass over an independent item and revisit it on the next
pass. Keep its original wait time. A required recipient, the head of an
ordered queue or the current generation cannot be skipped. Roll back the
affected change when its required row is busy. Record consecutive skips,
the age of the oldest eligible work and recovery. A long wait alone
cannot prove a cycle. After a minute of sustained sweep, placement or
event contention, warn the operator, group repeated warnings and report
recovery. Follow the
[telemetry policy](0195-telemetry-leaves-through-otlp.md) for repeated warnings.

Distinguish a confirmed rollback from a lost commit reply. In the latter
case, reconcile with the writer using the original request identity and
receipt. Only repeat a change when the same key and input cannot create
a second effect. Recheck access before disclosing a stored result.
A missing receipt alone cannot prove rollback. For a manual change
without a reliable identity, report that the outcome is unknown and
refresh the relevant state. A new request requires a new user action.

## One publication rule for all event writers

Extend [ADR 0215](deprecated/0215-work-queues-can-start-items-in-smaller-groups.md)
to every writer of the shared event stream. That decision continues to
govern Queue admission and delivery.
Finish business decisions and secure the rows needed for publication
before taking the sequence lock. A writer holding business locks must
try the sequence lock without waiting. On contention it rolls back the
local change and rechecks it on retry. Compatible writers share a lock
key during rollout. Allocate and insert events at the end
of the transaction that makes the change. Preserve local ordering, reads
of pending events, rollback to a savepoint, Fold order, and commit order
across writers in the same database. A reader resuming from `Last-Event-ID`
must not skip a committed event because a lower number committed late.
Keep the [visibility rules for an unreachable Node](0133-a-list-says-how-many-items-it-could-not-confirm-for-each-silent-node.md).

A signal to refresh a view can be coalesced if the reader checks stored
state independently. Preserve the events that advance a consumer's cursor.
For example, a knowledge job uses the same ordered stream to discover
new messages. Refreshing a screen cannot repair a skipped message there.

A sequence alone can expose a higher number while a lower number is
still uncommitted. A reader resuming from the higher number would miss
the late commit. Even a late insert can block on a foreign key if the
writer has left the referenced rows unprotected.

## Related decisions

- [Pod placement and item slots](deprecated/0209-each-work-queue-item-runs-its-own-internal-topology.md) separate contention from a shortage.
- [Authority Changes](0121-an-authority-change-raises-a-flag-and-new-work-checks-it-at-its-entrance.md) govern what can outlive the original checks.
- [Authorization Decisions](0116-a-repeated-check-adds-no-audit-row-and-what-a-run-has-read-is-rechecked-on-its-own-schedule.md) retain evidence across worker failures.
- [Drive indexing and model changes](deprecated/0160-deliverables-live-in-node-drives.md) separate paid work from publication.
- [Provider calls](0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md) leave every transaction before they start.
