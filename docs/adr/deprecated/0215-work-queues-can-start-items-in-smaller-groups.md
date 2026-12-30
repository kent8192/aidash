---
status: deprecated
---

# Work Queues start one item per dispatch

Accept a wave together, start its items one at a time and let them run concurrently. A busy Card or receiving Run delays the operation that needs it. Independent items can still finish.

## Context

In [#1673](https://github.com/kent8192/aidash/issues/1673), a Work Queue grew from four slots to eight with 28 items waiting. Seven writers waited for the global event sequence lock and seven worker lease renewals were blocked. The oldest observed waits were 94 seconds for the lock and 61 seconds for renewal.

Later, a writer held the event lock and waited for a receiving Run while another writer held that Run and waited for the event lock. [Further reports](https://github.com/kent8192/aidash/issues/1673#issuecomment-7669409460) showed cycles involving different Runs and the queue's Card Thread. These reports do not identify the earlier long-running transaction.

## Wave admission and dispatch

Keep [wave admission](0209-each-work-queue-item-runs-its-own-internal-topology.md) atomic. With `final: true`, the submitter hands off its work in the same transaction that accepts the entire wave. The wave still has one manifest.

The [concurrency window](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md) determines how many items may run. Once a Deployment enables single-item dispatch, a transaction starts at most one Work Queue Item across all queues and Task Plan entries it touches. Commit its Item Task, all initial Participant Tasks and deliveries, the [Subnode Journal](0197-subnode-journal.md) event, projections and receipts together. If two Readers receive the same page, either both receive it or neither does. An extra commit per subsequent start keeps a conflict on one page from undoing earlier starts.

Starting a plan still creates its teams, ordinary Participant Tasks and all declared source waves together. A Pass to several queues transfers responsibility and registers one item per destination queue atomically. Further dispatches follow promptly after commit.

### Selection and receipts

Each dispatch selects the first eligible item in ascending `item_id` order across the queue's waves. A newly submitted A can start ahead of an older Z. The order is deterministic, and sustained arrivals with smaller IDs can delay Z.

When the queue can start work, an explicit `queue_enqueue` includes the first dispatch in the transaction that accepts the wave. A conflict during that dispatch rolls back acceptance too. The receipt counts the submitted wave's accepted items in `enqueued`. Its `dispatched` and `child_tasks` describe only that wave's starts committed with acceptance. If another wave's item starts, return `dispatched: 0` and `child_tasks: []`. Repeating the same request with the same Run and operation key returns the original receipt even after later dispatches.

Keep the tasks reported by `work_handoff` separate from the tasks whose completion wakes the Conductor. Finishing an ordinary item leaves the Conductor asleep. Even when a team consists entirely of queues, the host must wake the Conductor when the work it oversees ends or requires intervention under ADR 0209.

### Scaling and continuation

Recheck admission before each subsequent dispatch. Suppose four items are running when the window grows to eight. A, B, C and D are eligible, in that order. If a person lowers the limit to six after A and B start, C and D remain pending. Waiting spends no attempts and reserves no slots. A stop, a Budget refusal or a capacity wait also takes effect before the next dispatch.

Commit the scaling decision and the observations it consumed once, before dispatch. If the first start rolls back, the window stays at eight and retrying cannot count the same model responses again. Continue in fresh transactions, giving other queues and Cards turns. A continuation checks eligibility without advancing the scaling round. The regular five-second evaluation picks up work after an interruption or restart. Spare slots can fill between evaluations.

## Journal compatibility

Keep the full-batch check for existing `Taken` events. Give a single-item dispatch a distinct record whose replay checks that the item was first among those eligible at that point in the stream. Replay must neither weaken validation of old records nor consult today's limits to decide what was admissible then.

Enable the new format per Deployment. While old readers remain, writers keep producing full batches under the original rule. Verify that every server and worker can read both forms before enabling single-item writes. After activation, roll back only to builds that can read both forms. Leave recorded history intact.

## Settlement and the next start

Settle independent items separately. If A has two recipients and one is busy, roll back A's settlement and both deliveries. B can still settle and reach its own recipient, even within the same queue. Send the wave manifest only when all its items have settled.

When A frees a slot, commit A's completion, notifications and downstream queue registrations together. Start the next eligible item in a fresh transaction immediately afterward. If that start encounters contention, A stays complete and its notifications stand. This boundary applies even when A creates the next item through a downstream Pass.

## Event order

The event and locking rules cover the entire transaction that performs a Work Queue operation. This includes a Participant completion, cancellation or remote operation that reaches queue settlement or delivery through a shared helper. Transactions outside that scope keep their existing lock behavior.

Defer global event sequence allocation and insertion until the end of the same transaction. Finish dependency walks and authorization reads before taking the sequence lock. Preserve event order within the transaction and commit order across transactions so a reader resuming from `Last-Event-ID` misses nothing. The writer must see its own events, including the effects of rolling back to a savepoint. Other readers see only committed events.

For example, a parent can Fold child Task Layers in the transaction that completes those children. The Fold must observe the same child completion order that the committed `task.completed` events will show. Each Layer's stored completion sequence must match its event.

## Card and receiving Run contention

Lock only the receivers the operation needs. Before or after taking the global event lock, yield immediately if the Card Thread or a receiving Run is busy. Waiting could block renewals for a Run the sender already holds. A busy Card still requires settlement and a busy receiver still requires delivery. Treating either as absent could silently lose work.

Propagate the original transient database error through any nested savepoint. The transaction owner rolls back the whole uncommitted operation, including its pending events and receipts. Earlier commits stand. A later settlement failure leaves a committed handoff intact.

For either busy row, the owner makes one attempt per activation. Background work resumes on the next evaluation. A worker uses the existing temporary database failure path to retry the step about one second later with the original operation key. Recheck the operation against current state on retry.

Record recurring contention and keep retrying while the operation remains valid. Contention spends no item or Run failure attempts and has no cumulative retry limit. The separate Journal sequence conflict policy still permits five attempts including the first.

## Acceptance for #1673

Race a Run write with dispatch, settlement and notification on a large dependency graph while ordinary workers renew their leases. Measure time waiting for the global event lock separately from time holding it. Measure through commit or rollback. For each tested Work Queue transaction, require all of the following.

- No ordinary worker misses a renewal deadline.
- The longest event lock hold is shorter than the configured worker renewal interval. A 30-second lease gives a 10-second interval.
- No dependency traversal occurs under the event lock. No operation waits for a busy Card or receiving Run, including before it acquires the event lock.

Repeat the operation with the same key and compare replay with committed state. Check event order on reconnect, one delivery per intended recipient, no missing notices and no partial records after rollback. The queue must progress without an operator resubmitting work or setting a concurrency ceiling.

Exercise these boundaries in the same suite. The Card race needs the [team settlement path](https://github.com/kent8192/aidash/pull/1527) and fresh Card and Run IDs. A build without that path cannot demonstrate the fix.

| Scenario                                                                                              | Expected result                                                                                                                                              |
| ----------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Grow from four to eight, roll back the first start, then lower the limit to six after two starts      | One scaling decision, two new running items and no attempts spent on the remaining items                                                                     |
| Start multiple source queues, interrupt continuation and restart                                      | All waves registered, at most one initial item started across the transaction, remaining eligible items recovered                                            |
| Block the second Reader during the first dispatch of a final submission                               | The submitter retains its work. Neither Reader receives anything until a same-key retry commits one wave and both deliveries                                 |
| Accept a wave while another wave's item starts                                                        | The submitter sees no other wave's Task IDs, including on receipt replay                                                                                     |
| Hand work to a team with only a queue                                                                 | The first ordinary item completion leaves the Conductor asleep. Completion of the team wakes it                                                              |
| Complete two children and Fold their parent in one transaction, then repeat with a savepoint rollback | The Fold sees only surviving completions, in the same order as their committed events                                                                        |
| Race a Participant transition with settlement of a sibling on the same Card                           | Both make progress after contention clears, with no event lock cycle or premature Conductor wake                                                             |
| Hold the Card or receiving Run during nested completion, before and after event lock acquisition      | The owner receives the original transient error, rolls back the entire transaction and retries once per activation. The busy row is never treated as missing |
| Block one of A's recipients while B finishes                                                          | B reaches its recipient once. A's deliveries commit together on retry and its wave returns one manifest                                                      |
| Let A complete and block the next start in the slot it freed                                          | A stays complete. Its notices and downstream registrations appear once while the next start retries independently                                            |
| Replay a stream spanning the Deployment switch                                                        | Both formats reproduce the committed state. Reject an incomplete legacy batch and a new dispatch that skips the first eligible item                          |

## Amendment on 2026-12-16 for readmission and event order

An item returning to a running slot counts toward the same one-item
limit as a fresh start. Keep its existing Item Task and attempt on
resumption. Commit the slot, required deliveries and Journal change
together. Immediately reassess the next candidate in a fresh transaction.
A lower limit, a stop or a Budget refusal can intervene. A worker
resuming placement for an item that still has its slot takes no new slot.

Suppose an earlier wave's `p1` can resume when an explicit enqueue submits
`p2`. If `p1` is first eligible, resume it and accept the new wave together.
A conflict rolls both back. On success the new wave's receipt says
`enqueued: 1`, `dispatched: 0` and `child_tasks: []`. Replaying the
request after `p2` starts still returns that receipt. With two slots
available both items can progress in successive commits. If the limit
drops to one between them, `p2` waits.

Before writing a new record, check every reader and recovery build against
the full set of records the Deployment can produce, including readmissions.
Prove the outer commit boundary separately. Several one-item records can
still share a transaction.

[ADR 0220](../0220-local-transactions-have-one-owner-and-publish-events-at-commit.md) extends the event order rule to every
writer of the same stream. It replaces the exemption for other writers
above. The busy receiver and settlement rules still apply here.
