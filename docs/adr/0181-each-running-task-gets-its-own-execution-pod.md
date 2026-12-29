# Each running Task gets its own Execution Pod

Amended by ADR 0195 (2026-12-09): a Space Base segment the Runner accepts counts as a Runner observation and extends the provisioning lease.

Amended on 2026-12-29 (#2793): the server keeps the idle clock (ADR 0217). The Runner reports how long each Pod has run no command, and the server stops a Pod after 5 minutes, once its final checkpoint is saved ([ADR 0278](0278-ephemeral-task-layer-volumes-and-externalized-runner-journal.md)). A command, a time-limited Background process, a Live preview or a viewer keeps the Pod.

Decided on 2026-12-02 for #1233 and #1239 (decisions 5–9 and 12). Amends [ADR 0111](0111-agents-work-in-a-shared-scratch-space-and-keep-only-what-they-register.md) and [ADR 0162](0162-each-node-has-a-shared-scratch-space.md).

A Scratch Space no longer has one Execution Pod. Each running Task gets its own gVisor Pod, 1 CPU and 2 GiB by default. The Space's capacity is the total for all of its Task Pods; beyond it, work queues. One Task's memory, process or disk runaway now ends in that Task's Pod.

## Storage

[ADR 0210](0210-task-layer-storage-grows-with-use.md) amends the Task Layer rule below. The default 20 GiB is the ceiling. Adaptive allocation starts at 2 GiB by default.

- **Image.** The Space's image is the Pod's read-only rootfs and is no longer copied into a volume.
- **Task Layer.** Each Task Layer is its own ReadWriteOnce volume, 20 GiB by default and expandable within the Space's capacity. The Task sees the image and the Space Base under it.
- **Space Base.** The Space Base is a content-addressed manifest (path to digest) in the Tenant blob store. It reuses Drive blobs but is not visible to users. Each node keeps a read-only cache of 200 GiB, evicting unused versions first. A Pod mounts only its own Space's directory of that cache.
- **Deltas.** Parent and child deltas, and Folds, move between Pods as manifests in the blob store.
- **No RWX.** No storage is shared read-write between Pods.

## Generations and leases

The server keeps one row per Pod: its Scratch Space, its Task, a generation, a state, its capacity and a lease. A Task also has a generation.

- The Runner and the in-Pod supervisor refuse any request whose generations do not match.
- Fold and Drive publication check the Task generation in their database transaction.
- A request for a newer generation of the same Layer is adopted only on these routes: `/v2/pods/ensure`, `/v2/pods/delete`, `/v2/runs/stop`, `/v2/runs/stop_sessions`, `/v2/layer/checkpoint` and `/v2/layer/quiesce`. Any other route, another Layer or an older generation is refused as `stale_generation`.
- Adopting a placement stops the previous placement's Pod (`pod_lost`) before the request runs. This is safe because the server has already advanced the generation, so the old incarnation is fenced and its commands are refused.
- The Runner renews each lease every 10 s. After 30 s without a renewal the Pod is lost and its generation advances.
- Commands in flight are reported as interrupted with an unknown outcome and are not replayed. The Runner-local epoch is gone.

## Lifecycle

- **Warm pool.** Pods are kept per Space and image, only for Spaces that ran a Task in the last 30 minutes, 2 per Space by default (a Deployment setting allows 0–16). A running Pod cannot gain a volume, so a pool Pod starts with an empty Task Layer volume and its Space's cache directory.
- **Idle stop.** A Pod stops after 5 minutes without a command and keeps its volume.
- **Long-lived processes.** A time-limited Background process or a Live preview keeps it running within its limit. Processes left behind stop with it.
- **Sessions.** A lost Python session is reported on next use. stdio MCP servers start again on their next call.
- **Checkpoints.** Where volumes cannot move between nodes, the layer's delta is saved to the blob store at each Stint end.

## Shared Pod mode

A Deployment may allow a Scratch Space to let several of its Tasks share one Pod, for density. It is off by default and not available to Docker-mode Spaces.

- **Separation inside the Pod.** Each Task gets its own mount and PID namespace and its own non-root uid. Commands run without `SYS_ADMIN`, `SETUID` and `SYS_RESOURCE`.
- **Limits.** The process limit, counted per uid, becomes a per-Task cap. Memory stays shared, and the Space's settings say so.
- **Task Layers.** They are directories on that Pod's volume, so a Task stays on its Pod.
- **Escape tests.** The mode ships only after escape tests pass: absolute paths, symlinks, hardlinks, rename races, inherited descriptors, ptrace, `/proc/<pid>/root`, signals, uid switches, rlimit changes and stale generations.

## Measured basis

kind with runsc 20260921.0 systrap, `private/podcost-1233/`:

- An idle sandbox costs 23–27 MiB of host memory and 43–49 host tasks, whatever its size. A real-shape Pod costs 66–76 MiB.
- A warm first command takes p95 0.25 s. A restart takes about 6 s.
- Copying the image took 45–134 s. Image-as-rootfs starts in about 1 s.
- Writes to runsc's rootfs overlay count as Pod memory, so Task Layers live on volumes.

## Considered options

- **Keep one Pod per Space with better admission.** The Pod remains one failure domain for every Task. An out-of-memory kill takes all of them, and gVisor cannot cap memory per process group inside one sandbox.
- **One Pod, a namespace per Task, as the default.** It is denser, but memory is not separable inside the sandbox. It remains as the optional shared Pod mode.
- **A shared filesystem (RWX, NFS, Filestore) for the Space Base.** It adds a dependency every Deployment profile must run, and one server becomes the failure domain again.
- **Pool Pods that belong to no Space.** A running Pod cannot mount another Space's volume, and mounting the whole cache would expose other Tenants.

## Consequences

- Usage is still billed per Scratch Space, as the sum of its Task Pods.
- Each Pod's fixed cost is about 70 MiB, about 3.5 % of a 2 GiB Pod.
- A cold Task start takes seconds when the image is on the node, and a pull when it is not.
