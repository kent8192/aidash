# The server runs the Task Layer state machines and the Runner only observes

Decided on 2026-12-14 in #1731. This amends [ADR 0181](0181-each-running-task-gets-its-own-execution-pod.md) (Generations and leases, Checkpoints), [ADR 0009](0009-gcp-environments-share-one-gke-cluster-with-pinned-gvisor.md) (the Runner journal) and [ADR 0180](deprecated/0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md) (network-disk profiles). It keeps [ADR 0194](deprecated/0194-a-restarted-participant-continues-in-its-old-task-layer.md) and [ADR 0210](0210-task-layer-storage-grows-with-use.md).

## Context

The state of a Task's execution storage lived in six places: the server database, the Runner journal, a placement file inside the Pod, the node guard, Kubernetes objects and the blob store. No single place said what a Task Layer was doing. The server inferred it from about a dozen columns that no constraint tied together, and the Runner kept its own copy of placements, claims, storage bindings and, while a release was pending, the only copy of a waiting archive. The Runner also turned Kubernetes reasons into state names.

On the OCR rig on 2026-12-13, the two copies disagreed 984 times in 11 hours (`stale_generation`). Layers stayed in phases whose exit depended on a report that could no longer come: checkpoint delivery retried every 10 seconds without end, a Pod waiting for termination proof stayed draining, and ended Tasks kept their storage reservation (#1577, #1710, #1716).

## Decision

1. **The server database is the only source of truth.** One pure function in `aidash-domain`, `scratch::lifecycle::next`, changes the state. It takes a Task Layer's whole slot (its Layer, Pod, checkpoints and storage growth) and one event, and returns the new slot and the commands the server carries out after it commits. Time enters only as an event. Each state column is written only with a value `next` returned; a static check rejects other writes.
2. **Four machines, related by guards.**
   - The Pod has six states: Provisioning, Pooled, Running, Draining, Stopped and Lost. Its generation is the fence and advances whenever an incarnation ends. An incarnation that ended without proof that it stopped stays _retiring_ until a report proves it gone; several may retire at once. A Running Pod that stops answering stays Running with its readiness as data.
   - The Task Layer has seven states: Active, Stowed, Saving, Unsaved, Recovering, Releasing and Released. **Stow** frees the volume while the Task waits; **Release** frees it for good after the Task ended. The outcome of a Release is saved, discarded or missing.
   - A checkpoint is pending, saved, lost or missing. A final copy is taken only once no sandbox of the Layer can write. A counted failure waits 1, 2, 4, 8 and 16 minutes; after five, the Layer is Unsaved and waits for a person, who can try again or, once the Task ended, discard it. A request with no answer for 30 minutes is asked again without counting.
   - Storage is Steady, Short or Growing, with a write hold. While the Task runs, unconfirmed growth keeps its reservation (ADR 0210). When the Layer leaves Active, the pending growth is withdrawn.
   - The guards: a volume is deleted only after a final copy is saved or a person discarded the Layer; a sandbox needs its volume; the reservation follows the volume and returns when the volume is gone.
3. **The Runner is stateless for Task Pods and Task Layers.** It reports **Runner observations** and decides no transition. The kinds are fixed: `pod_started`, `pod_gone` (with a reason: stopped, lost, oom or evicted), `termination_confirmed`, `volume_gone`, `snapshot_uploaded`, `volume_resized`, `node_gone` and `orphan_observed`. A new kind is added together with its row in the transition table. The Runner watches Kubernetes and reports at once, lists everything at start and every 5 minutes, and keeps the 10-second lease renewal. A report about an older generation, or about a claim the server does not know, is dropped and counted. A state that has waited 10 minutes for its exit report is warned about once per Layer.
4. **Commands are idempotent and the server repeats them until answered.** A command names the generation or claim it is about, so a repeat cannot act on a newer incarnation. `EnsurePod` names the volume it must mount; the Runner refuses with `layer_gone` rather than mount a blank volume in its place. A Layer that starts again from a saved copy gets its files through the placement ([ADR 0255](0255-keep-blob-io-outside-transactions-and-materialize-checkpoint-trees-asynchronously.md) §2c); the command only names the copy they came from. Deleting a volume that is not there answers that it is gone.
5. **Each other place has one role.**
   - The placement file inside the Pod is a fence written once from server values; it dies with the Pod.
   - The node guard proves termination. It keeps only facts it can derive again, PID-reuse stamps and its own cleanup retries.
   - Kubernetes Pods carry physical facts plus Pod and Task generation labels. A claim outlives Pods, so its labels name only its Task Layer and Scratch Space, and they never change (#2172). Its UID and the Pod's generation labels fence every operation on it.
   - The blob store holds immutable copies that server rows name by digest. The node cache and half-sent blobs are disposable.
   - The Runner journal keeps operations only (commands, sessions and output, ADR 0009); it holds no Pod or Layer state. The Runner no longer keeps `storage.json`: the server sends the placement and capacity on every call, and the Runner compares them with the claim's spec.
6. **When a node is gone, every sandbox on it counts as stopped.** A deleted Node object, or one with the same name and a new UID or boot ID, is `node_gone`. The report names the incarnation that ended: its UID, and its boot ID when only that boot ended. The server applies it only to sandboxes recorded on that incarnation, never to a later boot; a sandbox recorded before boot IDs were kept is retired by its Node object or by a complete listing. It is the exit from `termination_unconfirmed` when the node guard went with the node.
7. **Task end, hand-over and Thread deletion.**
   - When a Task ends, its Pod drains at once, or at the latest limit of a remaining Live preview or time-limited Background process (ADR 0181).
   - A hand-over (ADR 0194) never waits. An Active, Saving or Unsaved Layer keeps its volume and becomes Active for the new Task. A Recovering, Releasing or Released Layer starts from its newest saved copy, or from the Space Base with a notice in the first Stint.
   - Deleting the Thread counts as a person's discard. The Layer rows go, and blob-store garbage collection removes copies nothing names.
   - Fold stays outside the machines; a Release does not wait for it, because Fold reads the saved copy.
8. **Network-disk Layers are saved and deleted too** (amends ADR 0180). A network-disk profile no longer keeps its volume after the Task ends.
9. **Releasing verifies without the Scratch Space lock**, then takes the lock, checks again and transitions, as waiting releases already do.

## Consequences

Any combination of columns is either a state in the table or refused by a database constraint, so a stuck Layer names the report it waits for. A Runner restart loses nothing: the full listing replaces watch reports that were in flight, and the server repeats the commands whose answers were lost.

A model test (`crates/aidash-domain/tests/task_layer_lifecycle.rs`, proptest-state-machine) runs `next` against a simulated cluster, node, blob store and Runner that answer in any order, lose reports on a Runner restart, lose a node or a volume, and fail snapshots. It checks that an ended Task returns its reservation, that generations only grow and one generation serves one Task, that a quiet slot has no running sandbox, that no volume is deleted while it holds changes no saved copy has, that a Runner restart loses no write the server allowed, and that every state has a way out. CI runs 2,000 cases; 100,000 run locally before a merge.

The migration adds the state columns without a backfill; rig databases are recreated.
