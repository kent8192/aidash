---
status: deprecated
---

# A Work Queue item writes to its Item Output Folder, and a failing queue holds

Decided on 2026-12-17 in #1846 and #1849. This supersedes in part [ADR 0193](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md): the host-assigned output prefix `/work/queues/<queue>/<item_id>/` and the circuit breaker that cancelled the rest of the queue. It keeps the Fold Scope of [ADR 0180](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md) and the Item Task of [ADR 0209](0209-each-work-queue-item-runs-its-own-internal-topology.md).

[ADR 0260](0260-applied-topology-carries-confirmed-plan-inputs-and-queued-revocations-hold.md) adds Authority Hold as a separate hold for confirmed-input revocations so they do not depend on Breaker Hold's pre-first-success rule.

## Context

In the #1818 OCR benchmark, Reader Participants wrote their text under `/work/queues/<queue>/<item>/`. That prefix sat outside the Fold Scope, which covers a Task's own `threads/` and `duties/` folders, `shared/` and plugin data. A warning from #1448 told the Readers their output would not reach the Space Base. Some moved their output elsewhere and some abandoned it, so the Judge found nothing to read. Failed Tasks do not Fold, so the failed items kept their captures in their Task Layers only. After the first five items failed, the circuit breaker cancelled the remaining 929 items.

Nothing checked that one item's result reached its declared recipient before the Conductor scaled out.

## Decision

1. **Item Output Folder.** Each item writes its results in `/work/threads/<Item Task's Thread>/queues/<queue>/<item_id>/`. The host names the folder in the item instruction (the wire field stays `output_dir`) when it binds the Item Task, from that Task's Thread. The folder is inside the Fold Scope and Folds whole: `.gitignore` rules and regenerable-tree exclusions do not apply inside it. The 2 GiB and 50,000-file Fold limits still apply.
2. **Verified delivery.** A queue's delivery is verified when its declared downstream recipient, or the Conductor when none is declared, reads one item's result by digest or accepts it with a Recipient Decision. The Conducting guide recommends a small trial with the same roles, tools and destinations before a large queue. The host does not gate scaling on it. A model may still work around a missing check, and a real failure stops the queue through the Breaker Hold below.

   > **Amended by [ADR 0253](../0253-task-settlement-typed-failures-and-deliverable-lineage.md), Section 4.** "The host does not gate scaling on it" no longer applies to a queue above the Pilot Gate threshold. There the host holds bulk dispatch until the intended consumer has read one sample. So that a failed sample cannot leave the other items waiting forever, the next pending item becomes the sample, and after three failed samples or a passed deadline a person or the Conductor decides in an Intervention. A Breaker Hold comes first when both apply. How a delivery is verified and the guide's advice stay as written here.

3. **Breaker Hold.** When a queue's first items fail one after another (five by default, before any success), the host holds the queue instead of cancelling it. Pending items wait and the queue dispatches nothing new. Failed items keep their Task Layers, and their waves stay open. The Conductor wakes with each failed item and its error, and the resumes it has left.
4. **Resume.** One operation resumes a hold, whether the Conductor calls `queue_resume`, a person presses the button beside the queue limit control, or a client calls `POST /api/threads/{id}/queues/{queue}/resume`. Held items run first, each in a new Item Task whose Participant Tasks continue from the failed item's Task Layers. Plan changes stay in Task Plan operations. The Conductor may resume a queue twice. The third hold waits for a person, who is notified only then. `queue_resume` carries the name of the queue only. When two teams of the Card that still work have a queue of that name, the call is refused with both teams, and a person resumes the right one on its Card. A team works until the Task Plan reads it as finished or stopped.
5. **Auto-resume.** A success during a hold resumes the queue without using one of the Conductor's resumes.
6. **Close.** A person may close a held queue with `POST /api/threads/{id}/queues/{queue}/close`. Its held failures become final, pending items are cancelled, their bound work returns to its askers, and each wave that ends delivers its manifest.
7. **Final failures.** A failure before the queue's first success may still join a hold and be retried, so it is not final until a success, the queue running dry or a close. Until then its bound work stays with the item, its exit recipients and wave waiter hear nothing, and its wave stays open. The Conductor still hears of each failure at once. A Conductor pinned before `queue_resume` cannot resume, so its first hold already goes to the person.
8. **Journal.** A resume is the Subnode Journal change `BreakerResumed`, which records whether an Agent or a person resumed. A close is `QueueClosed`. `Taken` and `ItemDispatched` carry the Item Task's Thread, so a replay rebuilds each Item Output Folder.

The Conductor declaration moves to 0.1.15 with the new guide text and `queue_resume`. Versions 0.1.13 and 0.1.14 keep its pinned guide. Registry migration `0129_queue_resume_tool` lets the descriptor validator accept the new operation.

## Consequences

An item's output reaches the Space Base, where the next reader finds it. A systemic failure no longer destroys the remaining items, and a retried item delivers its result once. Distinguishing infrastructure failures from logical ones remains #1848.

Records written under the old prefix are not migrated.
