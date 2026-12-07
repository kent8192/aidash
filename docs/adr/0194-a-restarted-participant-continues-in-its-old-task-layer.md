---
status: accepted
---

# 0194. A restarted Participant continues in its old Task Layer

Decided on 2026-12-07 in the #1384 grilling (decisions 5 and 9). Amends [ADR 0180](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md).

A Conductor's `topology_apply` restart has three faults. It dissolved the old team by cancelling only its Runs, so the old Tasks stayed RUNNING. Nothing Folded them and nothing pruned them. The new Tasks were Root Tasks, so they started from the Space Base, without the unfinished work of the Tasks they replaced. On a small cluster, the next builder then waited forever for room that the stranded layers held.

## Decisions

- **Dissolving or replacing a team ends its Tasks, not only its Runs.** Each replaced or removed member's Task is cancelled. As ADR 0180 says, a cancelled Task does not Fold.
- **A Participant replaced under the same id continues in its old Task's layer.** The layer, and its volume when it still has one, moves to the new Task in the transaction that cancels the old one. Cleanup therefore never prunes or releases it in between. The Pod's incarnation ends, which advances the generation, so the old Pod's lease renewal and pending writes fail their fence. If the old layer's volume was already released, the new Task starts from the layer's stored copy.
- **`from: "fresh"` starts over.** `topology_apply` takes `from`. The default is `previous`. With `fresh`, the new Tasks start from the Space Base, and the old layers are released like any ended layer.
- **The match is by Participant id.** A renamed or new Participant starts from the Space Base. A Participant whose Tasks are Work Queue items does not carry its items' layers over: each item starts from the layer of the Participant that enqueued it (#1386).

## Considered options

- **Fold the old Task before restarting.** This puts half-done, possibly broken work into the shared Space Base, and it breaks ADR 0180's rule that a cancelled Task does not Fold.
- **Snapshot the old layer into a new one.** This costs a second volume at the moment room is shortest. The cluster that showed the fault could not have held it.
- **Always start fresh.** This is what happened by accident, and the builder lost its work.

## Consequences

- A restart costs no extra storage, and the replaced builder's files are where the new one looks.
- The new Task's first Stint notice says which Task's layer it continues.
- A Conductor that wants a clean slate has to say so with `from: "fresh"`.
