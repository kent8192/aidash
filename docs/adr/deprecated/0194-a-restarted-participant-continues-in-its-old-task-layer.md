---
status: deprecated
---

# 0194. A restarted Participant continues in its old Task Layer

Decided on 2026-12-07 in the #1384 grilling (decisions 5 and 9), and extended on 2026-12-08 (decisions 11 to 14). Amends [ADR 0180](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md).

A Conductor's `topology_apply` restart has three faults. It dissolved the old team by cancelling only its Runs, so the old Tasks stayed RUNNING. Nothing Folded them and nothing pruned them. The new Tasks were Root Tasks, so they started from the Space Base, without the unfinished work of the Tasks they replaced. On a small cluster, the next builder then waited forever for room that the stranded layers held.

## Decisions

- **Dissolving or replacing a team ends its Tasks, not only its Runs.** Each replaced or removed member's Task is cancelled. As ADR 0180 says, a cancelled Task does not Fold.
- **A Participant replaced under the same id continues in its old Task's layer.** The layer, and its volume when it still has one, moves to the new Task in the transaction that cancels the old one. Cleanup therefore never prunes or releases it in between. The Pod's incarnation ends, which advances the generation, so the old Pod's lease renewal and pending writes fail their fence. If the old layer's volume was already released, the new Task starts from the layer's stored copy, subject to the missing-volume rule below.
- **`from: "fresh"` starts over.** `topology_apply` takes `from`. The default is `previous`. With `fresh`, the new Tasks start from the Space Base, and the old layers are released like any ended layer.
- **Every Topology is a team, whatever its size.** A Topology with one Participant used to run on a separate path. That path created a leader Subnode and a new Task for each `work_handoff`. It refused any change while the Participant had unfinished work, so a stuck Participant could not be restarted, and a person's cancellation lost its work to the next Task. Both that path and the one for a single remote Node are gone. A single Participant now keeps one Task that `work_handoff` reaches as a notice, and the restart and handover above apply to it unchanged. Saved one-Participant Topologies are not migrated: the next `topology_apply` replaces them through the team replacement, which refuses while their Participant has unfinished work.
- **The match is by Participant id.** A renamed or new Participant starts from the Space Base. A Participant whose Tasks are Work Queue items does not carry its items' layers over: each item starts from the layer of the Participant that enqueued it (#1386).

## Considered options

- **Fold the old Task before restarting.** This puts half-done, possibly broken work into the shared Space Base, and it breaks ADR 0180's rule that a cancelled Task does not Fold.
- **Snapshot the old layer into a new one.** This costs a second volume at the moment room is shortest. The cluster that showed the fault could not have held it.
- **Always start fresh.** This is what happened by accident, and the builder lost its work.
- **Keep the one-Participant path and add restart and handover to it.** This gives the same outcome twice, in two implementations that would drift apart. A one-Participant Topology would also keep its own Card shape and its own `work_handoff` result.

## Consequences

- A restart costs no extra storage, and the replaced builder's files are where the new one looks.
- The new Task's first Stint notice says which Task's layer it continues.
- A Conductor that wants a clean slate has to say so with `from: "fresh"`.
- A one-Participant Topology shows one Card for its Participant, not one per hand-over, and Folds when that Task ends. `work_handoff` always answers with `team_wait`, `dispatch` and `team_tasks`.

## Amendment (2026-12-13, [#1577](https://github.com/kent8192/aidash/issues/1577))

When a Task Layer volume is missing under [ADR 0180](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md), allow an otherwise eligible `from: "previous"` restart only if the existing restart mechanism can establish that the available version includes the Task's last write. A preserved archive, a `saved` status or a matching generation alone cannot establish this. An older copy can bring back a file the Task deleted in its last Stint.

If the final state is uncertain, refuse both an implicit and an explicit `previous` restart. Explain the missing volume, say whether a readable version is available and offer `from: "fresh"` to start from the Space Base. Only an explicit choice of `fresh` starts over. It leaves the old Task Layer subject to the same preservation rules.

## Amendment (2026-12-14, [#1710](https://github.com/kent8192/aidash/issues/1710))

A hand-over keeps the Pod and gives its Task Layer to a new Task at newer generations. Under [#1639](https://github.com/kent8192/aidash/issues/1639), the Runner accepts the changed Task only when the server confirms, in the same lookup as the lease, that the new Task owns this exact Task Layer, and only on routes that adopt the placement. A cancelled successor's layer, however, is pruned, and its replaced Pods are searched, before any adopting request reaches it. Those routes were refused as `placement_not_successor` indefinitely, so the reservation was never released.

Pruning and the search of a replaced Pod's Runner archives now carry the same confirmation. The Runner accepts the confirmed successor on them without adopting the placement. An unconfirmed Task change, another Task Layer or a placement that is not newer is still refused.
