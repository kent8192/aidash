---
status: deprecated
---

# A Subnode Journal records the life of one team

[ADR 0215](0215-work-queues-can-start-items-in-smaller-groups.md) defines single-item Work Queue dispatch, replay of earlier full batches and retries when the Card or a receiving Run is busy.

[ADR 0260](0260-applied-topology-carries-confirmed-plan-inputs-and-queued-revocations-hold.md) adds immutable `confirmed_inputs` to `AppliedTopology`, pins each attempt's `PinnedRevision` at `ItemDispatched`, and adds `AuthorityHold` queue transitions.

[ADR 0240](0240-conductor-requests-typed-continuations-and-wait-permits.md) amends the Subnode Journal to link Participant-originated Conductor Requests (Topology Requests, Task Plan proposals, and Conductor Questions) to the Card-scoped request lifecycle with ADR 0218 resolution effects while keeping `Send Hold` orthogonal to already-succeeded sends.

## Decision

Append one stream per Subnode. The Journal event is also the message delivered
to the next Participant or Node. It carries a sequence starting at one, the
optional causing sequence, a de-duplication key and the Card's trace ID. The
server supplies event times and identifiers. A Topology apply records resolved
versions, including pre-releases when requested exactly, and the bindings
selected for this team.

The domain admits a proposed transition against the folded state and its
applied Topology. It reuses the existing rules for asks, waits, pass pairs,
round budgets, fan-out, join wakes and queue dispatch. A refusal has its own
event and advances the stream. A repeated command key retrieves the original
receipt. An item settlement names the child Task that took the item. A retry
claims it with a fresh Task ID. A send outside a written link is refused at
the Journal write. The tool Guard and Egress retain their checks.

Append with Reinhardt ORM under a unique (Subnode, sequence) constraint. Commit
the event, item and Participant projections and delivery/receipt records together.
A conflicting PostgreSQL unique insert can wait for an uncommitted append.
Read the head and append at the end of the owning transaction, then commit.
The transaction that starts a planned team includes its Thread, source wave
and Participant Tasks. Keep model, HTTP and Runner calls outside the append-to-commit
window and publish outside effects after commit. A sequence clash rolls back the
whole entry point. Retry from the start up to five times with the original call
key, then return a retryable error. A retry reads the earlier receipt if its
key already committed. The Journal uses the caller's database connection.

After a conflicting append, load the winning events and check the original
command's preconditions. Preserve the Task and Run identity from the initiating
operation across retries. Replay the stream in sequence. Its unique event key
makes a repeated delivery harmless, even after later events have arrived.

A Task Plan entry reads finished when every routed piece and queue item has
ended. Empty work satisfies that condition. Materialize a declarative source
wave in the transaction that starts the entry. A parent stop reaches each
child Journal. The logical stop closes queues and ends held work immediately.
Workers still cancel the Runs and confirm remote stops before releasing capacity.
Cost is attributed to the requester, Card, Participant and exact model. The
requester's existing Budget pays for the operation.

## Send Hold

A Participant completes its third send with the same recipient, message kind
and text after trimming surrounding whitespace. The Journal records the hold
with that send and admits a notice to the Conductor in the same transaction.
Other messages can occur between the matching sends. The next send is recorded
and refused with `send_held`.

Each reported Participant cost checks every Participant's total against five
times the median among Participants with recorded spend. Three records for
distinct Participants are required. An even-sized group uses the mean of the
middle two costs. The comparison uses whole nanocredits and preserves a
fractional median. The requester's Budget ledger continues to record spend
under its own rules.

The Conductor can stop the Task or replace the Participant. A person with the
Task's abandon permission can lift a hold on the Thread. A lift records the
person and clears the repeated-send counters. The lifted Participant's next positive charge
checks the accumulated spend again. Other charges preserve the lift.

## Alternatives considered

- Updating one JSON column under the Thread row lock serialized independent
  teams and erased the sequence of decisions. Diagnosing a late write needed
  the history that the latest document had overwritten.
- An in-process actor per Card would need ownership transfer on failover and
  a durable protocol for concurrent writers in different replicas.
- An event-sourcing crate would introduce a second persistence abstraction
  alongside Reinhardt for a stream that needs one conditional append.
- A durable-execution engine would introduce another scheduler and recovery
  protocol alongside existing Task, Run and delivery machinery.

## Verification

Five proptests and five named stateright properties check terminal work, sole
holder and stale writes, parent stop, plan completion, and duplicate delivery.
The model runs the public decision and fold transitions with four Participants
in a star, three queue items and two independent stop requests. Either stop can
be delivered first, while the hub asks or answers and the queue dispatches,
settles or retries items. Every retry receives a fresh child Task. The model
also tries the previous Task on each retry and stale writes after reassignment.

The single-threaded debug build explored 17,953 distinct states in 15.292 s
on the development host on 2026-12-10. The test has a ten-minute deadline.
The existing foundation CI partition discovers this Cargo test target.

## Transition inventory for the server adapter

Audited on `e8608e3f5a`. The names below are in
`server/src/apps/identity/services/execution/conductor/`.

| Writer                                                                          | Change in the Subnode                                                                                                                                                                                                                                                                                                    |
| ------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| teams::conduct (apply), end_replaced_task                                       | Apply the resolved document and revision, bind its Conductor, link Threads, member Tasks, allowances and selected models. Keep compatible work and queues, remove or replace idle members and end replaced Tasks. Record start time.                                                                                     |
| teams::conduct (handoff), participate                                           | Hand work to the Entry Points. Ask on a written pair, wait for the reply, pass (including fan-out and bounded rounds), answer the asker or return at an Exit Point. A note wakes its recipients. A progress return keeps the work. A Topology Request goes to the Conductor. Refused operations include a circular wait. |
| teams::deliver, deliver_local, generated                                        | Bind a Node delivery to its source Task. Mark a woken member active, grant confirmed inputs, buffer notices before generation, bind the Run and drain pending inputs.                                                                                                                                                    |
| teams::returned, complete_returned_members, complete_returned_members_of_thread | Match the Node Task on return, record its result and wake recipients. Complete idle returned member Tasks and end their Runs after settlement.                                                                                                                                                                           |
| teams::requester_note, request_message, admit_notice, park                      | Publish to the linked Thread or Conductor and admit the notice or park the Run. Message bodies, ledgers and Run control retain their existing owners.                                                                                                                                                                    |
| work_queues::sync_queues, apply_person_limit                                    | Add, change or retire queue slots when applying the document. Apply or clear a person's ceiling.                                                                                                                                                                                                                         |
| work_queues::enqueue, handoff_sources                                           | Enqueue a named or generated wave for the upstream caller or Conductor, record waiter, instructions, inputs, criteria and source Task.                                                                                                                                                                                   |
| work_queues::dispatch_queue_batch, dispatch_pending_for_thread, card_pass       | Admit pending items under budget, capacity and queue limits. Increment attempts and bind a fresh child Task to each taken item.                                                                                                                                                                                          |
| work_queues::settle_in_tx, WorkQueueRuntime::on_item_settled                    | Match the child Task. Complete, mark Fold conflict, retry infrastructure failure, fail permanently, trip circuit and cancel siblings, park on sign-in/outage or flag unknown disconnect for reconciliation. Return the manifest and wake the waiter.                                                                     |
| work_queues::evaluate_queue, evaluate_card, evaluation_pass                     | Update the scaler, capacity wait, evaluation cursor and recently settled Task trees.                                                                                                                                                                                                                                     |
| stops::stop_team, close_for_cancelled_run, work_queues::close_queues            | Stop the Subnode or propagate parent cancellation. Close queues, cancel open items, end pending member Tasks, cancel member and item Runs and request remote stops.                                                                                                                                                      |
| plan::stop_task, apply_next_group, create_card                                  | Create the Task's team or stop its old team. Redo creates a new Task.                                                                                                                                                                                                                                                    |
| plan/node_stops::enqueue, reconcile, settle                                     | Request a remote Task stop, retain it while grants drain, confirm terminal status and wake the Conductor.                                                                                                                                                                                                                |
| plan::running_outcome, terminal, refresh, refreshed                             | Formerly combined held work, queues, member Tasks and outstanding remote stops, then wrote the derived execution back. Compute finished from the Journal. Track physical stop confirmation separately.                                                                                                                   |

Plan proposals, reviews, approvals, observations, setup waits, dependency groups and result
confirmations in plan.rs belong to the enclosing plan. Their execution effects on a
Subnode enter through the writers above.
