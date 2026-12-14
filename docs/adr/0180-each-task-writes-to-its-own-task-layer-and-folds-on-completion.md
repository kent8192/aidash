# Each Task writes to its own Task Layer and Folds on completion

[ADR 0210](0210-task-layer-storage-grows-with-use.md) adds the checks for reclaiming a waiting or paused Task's volume while preserving its Layer.

Decided on 2026-12-02 for #1233 and #1240 (decisions 2–4 and 12). Amends [ADR 0162](0162-each-node-has-a-shared-scratch-space.md).

Every Task writes to its own **Task Layer**, over a read-only **Space Base**. This applies to Root Tasks, child Tasks and every item of a fan-out. System changes such as `apt install` stay in the layer, so they have exactly one author.

A child's layer starts from the Space Base plus its parent's delta at that moment.

When a Task completes, its layer is **Folded**:

- a child Task Folds into its parent's layer, at the parent's next Stint start;
- a Task without a parent Folds its Thread or Duty directory into the Space Base.

Fold compares each path against the ancestor the Task started from. It uses the same conflict and merge engine as Drive publication ([ADR 0182](0182-drive-publication-checks-what-was-read-and-merges-by-file-kind.md)). Paths that cannot merge stay in the layer and are reported in the Completion Message.

A Fold leaves out:

- `.gitignore`d paths;
- `node_modules`, `target`, `.venv`, `__pycache__`, `dist`, `build` and `.cache`.

A Fold over 2 GiB or 50,000 files stops and points to the Drive.

Failed and cancelled Tasks do not Fold.

At each Stint start, a running Task takes in newer Space Base changes for paths it has not touched. A conflict on a path it changed keeps the Task pinned and tells the Agent.

The **Shared Directory** (`/work/shared`) and Agent Plugin data are shared the same way: last writer wins at Fold, and nothing is shared live.

Nothing removes a layer on a timer:

- An open Task keeps its layer.
- An ended Task keeps only what it could not Fold, until a Thread participant clears it or the Thread is deleted.
- Regenerable trees are removed at Task end.

## Considered options

- **Keep one shared filesystem and let Tasks coordinate (ADR 0162).** About 30 Runs in one Thread raced on files, runtimes and change tracking (#1178, #1184). A starting directory enforces nothing.
- **One layer per Root Task tree.** Children and fan-out items run concurrently, so they would race inside the tree.
- **One layer per Run.** Work would not carry across Stints and resumes.
- **Make a running Task see other Tasks' changes immediately.** That is the shared filesystem again. Taking changes in at Stint boundaries never moves a file under a running command.

## Consequences

- The isolation is an integrity boundary, not a read wall. Members of a Scratch Space may still read every layer. ADR 0162's copy rule applies to Task Layers: a copy into a layer needs read authority for everyone who may use the space.
- Exact System Change attribution comes from the layer, not from a scan (#1184).
- Collaboration between Tasks that run at the same time goes through the Drive or messages.

## Amendment (2026-12-07, #1384)

A probe on a 74 GiB cluster showed three gaps. A Conductor's scratch read created an empty 20 GiB layer of its own. A Task's ended layer held its volume forever. Nothing told the waiting Task why it waited.

- **A Task without a Task Layer reads the Space Base.** The server serves that read from the stored version. It creates no layer and no Pod. The result names the Base version it read. It also lists, at most ten, the Tasks of the Thread whose work is not Folded yet, among those the reader may see.
- **Reading another Task's layer is an inspection, not a collaboration.** `file_read` and `file_search` take `task` (a Card number or a Task id). A Run that can read that Task's Card may read the Task's layer, read-only. Others get the same answer as for a Task that does not exist. Collaboration between Tasks that run at the same time still goes through the Drive or messages.
- **What could not be Folded stays as a stored copy, not as a volume.** Once an ended layer's prune checkpoint is saved in the BlobStore, its volume is deleted. Reads of that layer, and a restart that continues it, use the checkpoint. The copy stays until a participant clears it or the Thread is deleted, as before. A network-disk profile whose checkpoint is not in the BlobStore keeps its volume.
- **Waiting for room says why and ends.** A Task whose Pod does not fit is told why: what is short, and which layers hold the room. The reason is also shown on its Kanban Card. It retries after 1 second, doubling to 30. After the Deployment's limit, the tool call ends with `TASK_CAPACITY_EXHAUSTED`. The limit is `task_pods.capacity_wait_minutes`: 10 by default, 1 to 60. The Run goes on.
- **The cluster's storage bounds a new layer.** Before a new layer is placed, the Runner reads the CSIStorageCapacity of the Task Layer storage class. A layer the cluster cannot provision waits with that reason instead of staying Pending. Where the driver publishes nothing, placement is as before.

The restart rule is [ADR 0194](0194-a-restarted-participant-continues-in-its-old-task-layer.md).

## Amendment (2026-12-08, #1402)

On a verification rig, 13 ended Tasks' layers held 260 GiB of a 500 GiB Scratch Space. Each had a Pod in state `lost` and a checkpoint that was not `saved`, and the release rule treated any checkpoint that was not `saved` as unsettled, so no volume was ever deleted.

- **The newest checkpoint decides.** An ended layer's volume is deleted when its newest checkpoint (by end time) is `saved`. Pruning replaces the older archives with one checkpoint of everything the volume still holds, so an older `lost` or `network` checkpoint no longer blocks the release. A newest checkpoint on a network disk still keeps the volume.
- **A lost checkpoint is taken again from the volume.** `lost` means the archive was not taken because the Pod generation moved on; the volume still holds the data. For an ended Task whose newest checkpoint is `lost`, or that has none, the checkpoint is taken again. There are at most 5 failed attempts, the first one minute after the loss is noticed and each later one twice as long after the previous failure (1, 2, 4, 8 and 16 minutes, about 31 in all). An attempt that cannot reach the Runner does not count; it only waits.
- **A layer that still cannot be saved keeps its volume and is shown as such.** It is marked "could not be saved" with its size, in the capacity-wait reason and in the Scratch Space's list of Task Layers. Nothing deletes it on a timer.
- **A person discards it.** `DELETE /api/scratch-spaces/{id}/task-layers/{layer}` deletes the volume of an ended Task's layer that could not be saved. A participant of the layer's Thread or an administrator of its Scratch Space may do so. Agents cannot: they see which layers could not be saved, but discarding data is a person's decision. The layer row stays, with who discarded it and when, and a read of it through `task` answers that it was discarded and no copy exists.
- **The capacity-wait reason says who holds the room.** Each holder is named with its Task status, Pod state, Run state and when the Run last changed (for example `Task d54ddabb…: 20.0 GiB (Task running, Run paused since 08:21 UTC, Pod stopped)`), so a person or Agent can choose what to stop. Offloading idle layers is #1405.
- **A layer whose volume is already gone releases its Pod row.** Pruning that finds no volume has nothing to save or retake, so the Pod row, which only counted capacity, is deleted and the layer is marked released.
