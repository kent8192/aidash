# The server never calls the Runner while a database transaction is open

Decided on 2026-12-15 in #1735. This supplements [ADR 0217](0217-the-server-runs-the-task-layer-state-machines-and-the-runner-only-observes.md) and generalizes its decision 9, which covered only Releasing.

## Context

On the OCR rig, operations that called the Runner while holding the Scratch Space lock or a Task Pod row lock blocked unrelated Runs of the same Space:

- capacity waits serialized on the Space lock (#1464);
- Task Layer cleanup blocked Pod lease renewals (#1533);
- a failed warm Pod retirement stopped later requests for the Space (#1546);
- archive verification kept leases from renewing (#1617).

After ADR 0217, the Task Layer machine's outbox and waiting releases called the Runner outside locks. Other places still did not:

- placing a child Task streamed the parent's whole volume under the Space lock;
- Fold read the volume inside the completion transaction;
- Stint start stopped the idle Pod and read the volume under the lock;
- Scratch Space and Thread wipes, `reset_system`, Layer inspection, the Goal Judge storage check and the journal session cleanup called the Runner inside open transactions;
- Operation reclamation and reconciliation exposed the Runner on their transaction scopes.

A Runner call can take minutes. For all that time, the lock or connection it holds stalls everyone behind it.

## Decision

1. **No Runner call while a database transaction is open.** There are no exceptions. Each operation reads in a short transaction, then commits or records commands for the outbox. Then it calls the Runner, or lets the outbox call it. Last, it opens a new transaction that applies the answer.
2. **The re-check is the state machine.** For Task Pods and Task Layers, the answer enters `scratch::lifecycle::next` as an event. `next` drops answers about an older generation and counts them. Callers do not compare generations and do not ask the Runner a second time. Other operations re-load their row and skip the answer if the row changed; the next pass retries.
3. **The types keep the Runner out.**
   - A locked section receives `Locked`, which holds the transaction and no Runner client. Only `Locked` takes the Space lock.
   - The application scopes for reclamation and reconciliation no longer offer Runner requests. Their use cases receive the Runner as a separate port.
   - A static check in the CI `scope` job rejects a Runner call in a function that takes a lock or receives a transaction.
4. **Placement and Fold read saved copies.** A child Task starts from its parent's newest saved copy, named by digest. A Fold reads a saved copy too, but never one from before its Task completed (amended on 2026-12-28, #2710). A completion on a mounted volume asks for a new copy, named after its Completion Message, and the Fold reads that copy or a later one. A Layer that is already being saved is asked for none: its Fold reads the final copy. An earlier copy lacks what the Task wrote since. A Layer without a volume holds nothing newer than the copy it starts from, so its Fold reads that one. If the copy does not exist yet, the locked section only records a snapshot request and returns a wait. A child Task's start and a Fold can therefore wait one snapshot longer than before. The gate before a completion (Completion Review, Fold Verification) asks for no copy (amended on 2026-12-29, #2710). The Task or its parent may be resumed and write again before the Task completes, and a copy named after the completion would then be out of date. The gate stops an idle Pod and reads its final copy, which is saved before the Pod goes ([ADR 0278](0278-ephemeral-task-layer-volumes-and-externalized-runner-journal.md)).
5. **Stint start never waits.** If the Space Base moved, the Stint records an idle stop and a snapshot request. It starts pinned to its previous Space Base and shows the existing pin notice. A later Stint rebases from the saved copy.
6. **Wipes and resets are recorded, then sent.** A wipe records its facts and the Layers' discard events. The commands go out after commit; they are idempotent and repeated until answered (ADR 0217, decision 4).
7. **Operation dispatch is idempotent by operation id.** The server commits "dispatching" before it sends the request and records acceptance afterwards. A resend after a crash is byte-identical. The Runner already answers a repeat with the existing record, and a different request under the same id with a conflict.

## Consequences

- One Space's Runs no longer wait behind another Run's Runner call.
- A crash between a Runner answer and its application loses nothing: the outbox repeats the command, or the next pass repeats the read.
- Child Tasks can start later, by one snapshot, when no saved copy exists. The Fold of a Task that completes on a mounted volume waits for one even when an earlier copy exists.
- A Stint can run one more Stint on an older Space Base.

[ADR 0224](0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md) applies the same rule to model and embedding providers.
