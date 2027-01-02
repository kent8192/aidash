---
status: accepted
---

# 0210. Task Layer storage grows with use

Decided on 2026-12-13 for [#1578](https://github.com/kent8192/aidash/issues/1578). Start a Task Layer small, grow its volume in place and count the entire allocation against the Scratch Space until release. Low usage can reduce the size of a future volume.

In the OCR run, 29 allocations of 20 GiB exhausted the Scratch Space's 580 GiB budget. Samples from three volumes showed usage around 16 MiB. Clearing a cache could free host storage while leaving every Task Layer allocation in place.

## Ceiling and allocation

This amends the storage rules in [ADR 0181](0181-each-running-task-gets-its-own-execution-pod.md) and [ADR 0190](0190-record-capacity-when-a-task-pod-is-allocated.md). Record the effective storage setting (20 GiB by default) as the ceiling when the Task Layer is created. Both operator requests and automatic growth respect it. The ceiling stays with the Layer through restarts, restores and settings changes. A new Layer can start even when its full ceiling would not fit. It has no guarantee of reaching that ceiling.

For each existing Layer, record the larger of its current allocation and the effective storage setting at migration as its ceiling. This preserves earlier manual increases. Leave existing volumes and their charges unchanged. Apply the new sizing rules when creating or restoring a volume.

Charge the Scratch Space for the full Task Layer allocation, including unused room while the Pod is stopped. [ADR 0206](0206-execution-pods-reserve-what-they-use-and-keep-their-capacity-as-the-ceiling.md) allows CPU and memory reservations to grow beyond the starting budget. Each storage increase must fit the Space budget. Give running Tasks' growth priority over new starts when they compete for room.

## Fresh volumes

Use adaptive sizing by default where the storage provider supports online growth and Aidash can reliably measure usage and available capacity in the physical pool serving the volume. When those capabilities are unsupported or adaptive sizing is disabled, allocate the configured ceiling up front. Never shrink a bound volume or replace a running Pod to reduce its allocation.

Start a fresh volume at 2 GiB by default, with a 1 GiB floor and a 1 GiB allocation unit. Respect the provider's minimum and allocation granularity. No rounding may take the allocation above its ceiling. Prepare Warm Pods at the floor in adaptive mode and expand them to the required size at assignment.

The Deployment Administrator sets the ceiling, initial size and floor and controls whether adaptive sizing is available. A Tenant Administrator may override the sizes within Deployment bounds and choose adaptive sizing where permitted. Aidash controls measurement intervals, growth thresholds and headroom.

### Choosing the next starting size

Keep history for each Participant within its Work Queue. This keeps a build's peak from setting the starting size for unrelated Readers. A new queue or a Task outside a queue starts with the configured initial size.

- When observed use reaches 80% of the starting size, raise the next starting size to 1.5 times peak use, subject to the ceiling.
- Before reducing the starting size, require at least ten minutes of low use and at least three recent items with peaks below half the starting size. Reduce by at most 20% per step. If that would round back to the same size, allow one allocation unit instead. For example, a 2 GiB start can fall to 1 GiB. Always preserve the floor and at least 25% headroom above observed peak use.
- Suspend reductions when measurements are missing or expansion is pending. Apply a reduction only to a fresh volume.

## Growing a mounted volume

Every ten seconds, have `node_guard` measure filesystem capacity, used bytes and space writable by the Task on the host. After 30 seconds without a trustworthy sample, suspend automatic adjustments, keep the existing allocation and show the reason.

Use the average net increase in used bytes over the last 30 seconds. Treat a net decrease as zero. Until there is a full window of observations, rely on usage and writable space alone.

```text
rate               = max(0, (used_now - used_30s_ago) / 30 seconds)
projected_use      = used_now + rate × 60 seconds
growth_target      = max(1.5 × current_allocation, 1.25 × projected_use)
```

Request growth when usage reaches 70% of measured filesystem capacity, writable space falls to 512 MiB or less, or the rate predicts exhaustion of writable space within 60 seconds. Round the target up to a whole allocation unit within the ceiling.

For example, if usage on an 8 GiB allocation rises from 4 to 6 GiB in 30 seconds, projected use is 10 GiB. The target is 12.5 GiB, rounded up to 13 GiB in 1 GiB units. If only 2 GiB is available, take the largest feasible increase and grow to 10 GiB. If exhaustion is still imminent, keep the capacity wait open.

### Concurrent requests and delayed expansion

Check the available capacity of the pool backing the volume. Free space on another node cannot expand a bound local volume. If the pool reading is temporarily unavailable, defer automatic growth and retain the existing allocation.

Allow one outstanding expansion per Layer and at most two per physical pool across all Scratch Spaces. Order requests by earliest predicted exhaustion, then least writable space, then longest wait. Reserve the increment under the same Space lock used for placement and account for pending increments across Spaces sharing the pool.

Persist the request and its reservation before issuing the increase. Reconcile the same request after a restart. Warn after 120 seconds and notify the administrator at the capacity wait deadline (ten minutes by default). A timeout alone cannot release the reservation. On confirmed failure, release only the unallocated increment. On success, count the new allocation once.

Confirm that the mounted filesystem has grown before declaring success. In the OCR pilot, the claim and allocation already showed 3 GiB while two consecutive volume samples still showed the old filesystem size.

## When to hold and resume writes

The 70% threshold triggers a growth request. It leaves [Command Admission](0185-admit-commands-by-pod-capacity.md) open. For example, a Task using 14 GiB on a 20 GiB filesystem at its ceiling can keep writing if it has enough writable space and no imminent exhaustion. Tell the Agent immediately when the ceiling prevents growth.

Hold new writes when growth cannot provide room and either writable space is at most 512 MiB or exhaustion is predicted within 60 seconds. Defer competing Task starts and further dispatch from the affected Work Queue while reclaiming room. Keep running commands alive. If one fails with a full filesystem, return its result to the Agent without replaying it.

On the affected Layer, allow file reads and searches, process inspection and stop, result collection and a dedicated file deletion operation. Deletion requires the existing write authority and stays within the Task's Layer. Defer file creation, edits and arbitrary shell or Python commands. Even a command intended only to inspect files can write to the Layer.

Resume automatically after two consecutive measurements ten seconds apart each show more than 768 MiB writable and no predicted exhaustion within 120 seconds. The wider margin prevents repeated stops and starts. A filesystem smaller than 1.5 GiB uses a third of its capacity in place of 512 MiB and half of it in place of 768 MiB, so a small volume that held can resume. Continue with the same Task, Layer and conversation. Admit deferred commands once and never replay failed commands.

Apply the existing capacity wait deadline (ten minutes by default). The distinction for [Work Queues](deprecated/0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md) is whether work has begun.

| Situation                                          | Outcome                                                                                                                                                          |
| -------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The initial placement times out before work starts | Return the item to the queue for fresh placement. A standalone tool call reports `TASK_CAPACITY_EXHAUSTED` under ADR 0180.                                       |
| An expansion wait times out after work starts      | Keep the same Task, Layer and conversation waiting. A fresh Task could repeat work already performed. Notify the Conductor and requester if recovery needs help. |
| The Layer ceiling prevents growth                  | Report the limit immediately so the Agent can free space or move outputs. Apply the same hold and resume thresholds.                                             |

Capacity waits consume no retry or failure allowance and do not trip the queue's circuit breaker.

## Reclaiming retained volumes

Keep the normal end-of-Task cleanup in [ADR 0180](deprecated/0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md). Under capacity pressure, reclaim eligible volumes in the following order.

1. Unassigned Warm Pods.
2. Ended Tasks with saved Layers.
3. Tasks waiting for a dependency or another Agent's reply.
4. Paused Tasks.

Before reclaiming a Task's volume, confirm that no process is still using the Layer. Verify the following without allocating a second volume while storage is scarce.

- The snapshot belongs to the same Layer and generation and covers every file to retain.
- The manifest and every referenced object are present and match their digests.
- No write occurred after capture. Recheck the generation and writer state before deletion.
- The storage required to restore the files can be calculated.

Keep the volume if any check fails. Retain the snapshot through a deferred deletion and release the allocation only after confirming deletion. A waiting or paused Task can then resume from its snapshot.

For a restore onto a fresh volume, use the largest of the floor, 1.5 times the uncompressed size of the saved data and 1.25 times the Layer's recent valid usage peak. This can be smaller than the original allocation. If the target exceeds the original ceiling, reduce the headroom and restore at the ceiling only if the data and filesystem overhead fit. Otherwise defer restoration and report the required capacity. Keep the snapshot until restoration succeeds.

## Verification before rollout

Run these end-to-end checks on the target storage class. The pilot observations above cover only part of the required behavior.

| Scenario            | Required evidence                                                                                                                      |
| ------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| Small start         | A Task with a 20 GiB ceiling starts with less than 20 GiB available when the initial allocation fits.                                  |
| Automatic growth    | Writing a disposable file through a Task triggers growth and makes extra space writable without operator intervention.                 |
| Continuity          | The Pod UID, Pod and Task generations and file contents survive expansion.                                                             |
| Repeated work       | Sustained low usage reduces the next allocation for the same queue and Participant while the bound volume keeps its size.              |
| Concurrent growth   | Competing Spaces share a pool without exceeding two expansions or double-counting available bytes.                                     |
| Exhaustion          | Writes wait, cleanup remains available and work resumes automatically without replaying failed commands.                               |
| Release and restore | Reclaim a verified Layer, restore it on a fresh volume and compare the files and their digests before continuing the Task.             |
| Restart             | Restart during expansion and verify the same request settles with exactly one charge and no lost reservation.                          |
| Fixed allocation    | An environment without the required capabilities starts at the ceiling.                                                                |
| OCR replay          | Compare progress and the duration and frequency of capacity waits against the fixed-size run using the same inputs and other settings. |
