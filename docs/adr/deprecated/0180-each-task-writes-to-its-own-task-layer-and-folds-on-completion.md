---
status: deprecated
---

# Each Task writes to its own Task Layer and Folds on completion

[ADR 0210](../0210-task-layer-storage-grows-with-use.md) adds the checks for reclaiming a waiting or paused Task's volume while preserving its Layer.

Decided on 2026-12-02 for #1233 and #1240 (decisions 2–4 and 12). Amends [ADR 0162](0162-each-node-has-a-shared-scratch-space.md).

Every Task writes to its own **Task Layer**, over a read-only **Space Base**. This applies to Root Tasks, child Tasks and every item of a fan-out. System changes such as `apt install` stay in the layer, so they have exactly one author.

A child's layer starts from the Space Base plus its parent's delta at that moment.

When a Task completes, its layer is **Folded**:

- a child Task Folds into its parent's layer, at the parent's next Stint start;
- a Task without a parent Folds its Thread or Duty directory into the Space Base.

Fold compares each path against the ancestor the Task started from. It uses the same conflict and merge engine as Drive publication ([ADR 0182](../0182-drive-publication-checks-what-was-read-and-merges-by-file-kind.md)). Paths that cannot merge stay in the layer and are reported in the Completion Message.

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

## Amendment (2026-12-13, [#1577](https://github.com/kent8192/aidash/issues/1577))

On the OCR rig, each affected Task still held 20 GiB after it ended. Checkpoint delivery kept retrying because the storage claim was gone. The pending delivery blocked pruning, which would have released the reservation.

This amendment applies to ended Tasks with a `stopped` or `lost` Pod and an outstanding Task Layer storage reservation. It covers initial checkpoint delivery, delivery after pruning, retakes and existing stalled deliveries. Live Tasks ([#1553](https://github.com/kent8192/aidash/issues/1553)) and layers already released ([#1555](https://github.com/kent8192/aidash/issues/1555)) remain outside this decision.

### Confirm absence twice

The Runner must find the expected persistent volume claim (PVC) absent during checkpoint delivery and again in the normal prune path after preservation, immediately before release. Both observations must match the same Task, Task Layer, Pod and their placement generations ([ADR 0181](../0181-each-running-task-gets-its-own-execution-pod.md)). No Pod may still be using the layer, including a writer from an earlier generation. Neither the pending capture that reported the absence nor a previous prune of the same generation may block the final check.

A failed lookup, a pending or unbound claim, or a missing archive cannot establish that the claim is absent. Releasing the reservation returns the recorded capacity to the Scratch Space budget. It neither requires an inventory of persistent volumes nor certifies that a physical disk was erased.

**If the claim returns, stop the release.** Resume normal capture only when the claim leads to the original volume. A matching name alone is insufficient. Leave a different or unidentified volume untouched, keep the reservation and explain why capture is blocked. A change of owner or placement generation invalidates the previous observations.

### Preserve the evidence before releasing the reservation

The replacement rule in #1402 assumes the volume still exists. Pruning must keep previous copies while a replacement is pending. If the volume goes missing, preserve the following in the Tenant's storage.

- **Verified captures.** Retain every saved checkpoint and its bytes. Recover complete Runner archives when their Task Layer, Stint and contents can be verified. An earlier capture cannot establish that a later Stint was saved.
- **Versions at capture.** When taking a new checkpoint, retain the exact Space Base and any inherited version, their contents and their association with that checkpoint. A later Stint can change the layer's base. For older captures, keep what can be established and mark gaps explicitly. Never substitute the current base for an unknown one.
- **Unverified material.** Preserve the remaining bytes and metadata of incomplete, corrupt or unverified archives separately. For example, a Runner may have the archive but no matching metadata. Exclude this material from successful saves, file inspection and restarts.

Keep all three through Runner replacement and garbage collection until an authorized person clears the Task Layer or the Thread is deleted. A digest without its bytes cannot establish preservation.

If a lookup fails, a copy's location is uncertain or the Tenant's storage cannot confirm preservation, keep the reservation and the source material, show the reason and retry.

**A previously saved archive can go missing.** Check the Tenant's storage, the Runner and any other recorded copy locations. Only successful lookups at all of them can establish that no recoverable copy remains. Keep the original save history and digest, record the subsequent loss separately and preserve any remaining material. The missing archive is unavailable for inspection or restart.

Once the Tenant holds all recoverable material and the records of any confirmed losses, repeat the PVC and Pod checks. A confirmed loss no longer holds the reservation. Release does not wait for file reconstruction.

### Record the outcome

After the final check, remove the Pod row that holds capacity and mark the Task Layer released in the same transaction. Record the missing volume as the release reason and identify each Stint whose checkpoint could not be captured. A `lost` checkpoint can be retaken from a volume. Confirmed absence ends those retries without recording a successful save or a person's discard.

Under the existing access rules, show the reason for the missing volume and whether a readable version is available in the Scratch Space's Task Layer list, inspection results and restart results. The ended Task keeps its original outcome. A readable earlier version can still lack the Task's final changes. [ADR 0194](0194-a-restarted-participant-continues-in-its-old-task-layer.md) governs whether a replacement Participant can continue the work.

### Why file reconstruction is separate

On the OCR rig, 100 Tasks with a Task Layer ended between 21:02 JST on December 12 and 03:00 JST on December 13. Missing claims blocked release for 10 of them. Across the entire observation period, 2 of the 11 blocked layers had saved checkpoint records. The one archive recovered had no entries under `/work`. The contents of the other are unknown. The capacity impact was clear, but this sample could not establish how many files readers could recover. [#1584](https://github.com/kent8192/aidash/issues/1584) covers reconstructing files for inspection and search.

### Verification

- End a Task with a saved checkpoint and a later pending capture. With the claim gone, observe normal delivery and pruning release its reservation, then place another Task that needed the freed space. Repeat with a claim that disappears after pruning. Neither case should require a manual database change.
- Interrupt preservation, verify that the reservation remains and the reason is visible, then restore access to the store. Check that a returning claim or a changed placement stops release.
- For a previously saved archive, make one copy location unreachable. Verify that the reservation remains. Then confirm the archive is absent at every location. Verify that both the original save and the later loss survive release, and that the missing archive cannot authorize a restart.
- Replace the Runner and run garbage collection. Verify the original digests of the saved bytes and their associated versions. Check that an incomplete archive survives in the Tenant's storage but cannot be read as a file or used to restart. Verify that an unknown historical base remains unknown.

## Amendment (2026-12-14, [#1710](https://github.com/kent8192/aidash/issues/1710))

On the OCR rig, 9 ended Task Layers (180 GiB) stayed in preservation indefinitely. Each had a checkpoint or capture from a Pod that an earlier restart had replaced. The Runner keeps a Runner archive in a separate folder for each Pod. Preservation searched only the current Pod's folder, so it could neither find nor rule out a copy in the earlier folder, and it retried indefinitely.

### A replaced Pod is another copy location

- **A saved Stint is settled by the Tenant's copy.** If the Tenant's storage holds the saved checkpoint's bytes and their hash matches, preservation does not search the replaced Pod. The Runner would hold the same bytes.
- **Search the replaced Pod's folder for any other Stint it recorded.** The server identifies the Pod and its recorded generation, taken from the checkpoint or capture. The Runner answers from that folder in read-only mode, even after the Pod retired. Found bytes are imported like any other Runner archive.
- **The Runner refuses a folder that names another Task Layer.** If the folder's placement names another Task Layer or a newer request than it recorded, the Runner returns a typed refusal. The lookup is then unconfirmed.
- **A folder or file that is gone confirms absence.** This includes a folder that the Runner's garbage collection removed and a recreated journal. The Stint is recorded as uncaptured, or as a subsequent loss if it was saved before.

### A blocked preservation is shown and a person can end it

When preservation fails, the Task Layer keeps its reservation and retries as before. The failure reason appears in the Scratch Space's Task Layer list. It also appears in the capacity-wait reason of every Task that waits for the Task Layer's room. While it is blocked, the person who could discard an unsaved Task Layer under the #1402 amendment can discard this one. The discard releases the reservation. It keeps everything already preserved, which stays readable. Material not yet preserved is given up. No timeout changes the state of a blocked Task Layer, because discarding data remains a person's decision.

### Verification

- Replace a Task's Pod once, then remove the claim after the Task ends. The reservation is released without a manual database change.
- Leave an unsaved archive in the replaced Pod's folder. It reaches the Tenant's storage before release.
- Make the replaced Pod's folder name another Task Layer. Check that the reservation stays and that the reason is visible. Check that a person's discard then releases the reservation and keeps the preserved copies readable.
