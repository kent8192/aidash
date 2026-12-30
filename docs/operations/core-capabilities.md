# Node capability implementations

Core capabilities are Node-provided operations declared through immutable
Registry descriptors. The Node owns their provider contracts and implementation;
the declarations are built-in definitions in every Tenant's Registry, and the
Sandboxed ones need the Tenant's Catalog Approval before use (ADR 0034).
See the [capability glossary](registry-capability-glossary.md) and
[Registry capability operations](registry-capabilities.md).

Native Agent registration and execution use immutable, qualified Bindings and
Provider descriptors. Required/default Builtins and approved Sandboxed Bundles determine
the exposed tool set. The runtime gate below verifies these implementations. Registry
declarations and catalog approvals do not grant authority over target resources.

## Supported execution boundary (runner/1)

Shell, Python and document parsing require the `aidash-runner/1` controller,
Kubernetes, the `aidash-gvisor` RuntimeClass and the trusted node lifecycle adapter
in `runner/crates/aidash-node-guard`. The controller runs on a trusted service host; submitted
Agent code runs only as UID 10000 in gVisor. It has no service-account token,
control socket, host mount, node credentials or unrestricted network access.

The controller verifies the image digest, namespace restrictions, effective
network policy, read-only root, capped `/work` and `/tmp`, process limits and
physical interpreter freeze/termination before admitting work. The node adapter
also verifies cgroup CPU/memory/process ceilings and disables swap for the
sandbox cgroup. A Kubernetes pod-deletion response alone is not termination
proof. Missing support makes execution unavailable; there is no host fallback.
A command or Python cell still running at its time limit is stopped, whatever
exit code it then gives. The limit counts from when it starts, so preparing its
sandbox does not use it up. Its result says `COMMAND_TIMED_OUT`, with the limit
and the revision its file changes were saved as. If the save is refused, the
result keeps `WORKING_EXPORT_REFUSED` and sets `deadline_expired`.

When Kubernetes is unreachable, the Runner keeps tracking an accepted command
and retries output, status and cancellation requests. The saved Area remains
readable and busy; a new command receives `AREA_BUSY`. Polling reports the age
of the last output preview. Egress is refused after the command's time limit.
After a further 30-second grace period, the Runner requests a stop and polling
reports that the stop is unconfirmed. The Run may continue with the saved files.

If the stop is still unconfirmed 30 minutes later, the Runner requests a normal
Pod deletion and keeps the Area busy until deletion completes. A completed
normal deletion proves the Pod stopped; an API response accepting deletion
alone does not. If stopped output cannot be read, the Runner retries for 30
minutes, then reopens the Area with its last saved files and reports that the
command's changes were not saved. It continues trying to retain the output
without publishing it for 24 hours by default; the Runner profile's
`uncertain_retention_seconds` overrides this interval. The Helm setting is
`execution.runner.uncertainRetentionSeconds`.

If a Pod will not disappear, a Deployment Administrator should inspect its
deletion timestamp, node health, node guard logs and allocation receipt and
finalizer. Restore the API server, node and guard so the Runner can confirm the
stop and release its finalizer. Do not force-delete a Pod whose node or writer
may still be running; keep the Area fenced until termination can be confirmed.
The fork probe first creates a child, then lowers its own hard process limit to
8 and verifies that further forks receive `EAGAIN`. It records both that probe
limit and the configured inherited limit. The node adapter separately verifies
the exact kernel cgroup ceiling. Admission does not exhaust the entire Pod's
host task budget, which also contains gVisor's own threads.

The pinned acceptance installation uses Kubernetes 1.37, Cilium 1.20.2 and
the gVisor release pinned in `runner/gvisor.json` (20260921.0). The image pins Python 3.13 and hash-verified Python dependencies
in `runner/requirements.lock`. The runtime image's final OCI digest is recorded
by the setup command and the admission result. Admission is required separately
on each architecture and deployment; a local arm64 result does not certify an
amd64 deployment.

## Journal Query

After a Run has offloaded a result, it can retrieve its own Context Journal.
Deployments with a Runner expose `journal_query`; Compose and Desktop without a
Runner expose `journal_search` and `journal_read` instead. Search returns short
matches with Journal sequence numbers, and read returns a bounded JSONL page
for an inclusive sequence range. Results are data, not instructions.

`journal_query` runs Python in its own Pod, separate from the Working Area
kernel, without network access or a writable Working Area. `journal()` returns
the parsed JSONL lines. Each call gets the current export and starts with no
variables, so a computation must fit in one call. An optional `journal_range`
limits the export to inclusive `from_seq` and `through_seq` bounds. Output is
size-limited and treated as data.

The export substitutes revoked or expired results, which only a Context
Journal recorded before #987 may hold. A change in withdrawal state, authority,
range, or Runner identity stops the previous session before new work starts. The
call reports `session_reset`; a subsequent call runs in a new session. The
session also ends when the Run ends. Each completed Journal read records its
range for the offload loop guard.

If the Runner does not settle a cell within the server's wait limit,
`journal_query` returns `journal_operation_pending` and the Run continues.
If the Runner reports a cell as failed, cancelled or uncertain without output
and does not confirm that its kernel stopped, `journal_query` returns
`journal_termination_unconfirmed` and the Run continues.
While the kernel is stopping, new Journal Query calls return
`journal_termination_unconfirmed`. Once the stop is confirmed, the next call
reports `session_reset` and a subsequent call can run in a fresh kernel.

Before returning a cell's output, the server checks access to the exported
Journal again. If access was withdrawn or the Journal generation changed, the server
records the discard and invalidates the kernel before acknowledging the
output. A later call resets the kernel even if access has since been restored.

## Execution Pods (runner/2)

The v2 runtime is opt-in and exposes a separate `aidash-runner/2` control
protocol. Existing shell and Python tools continue to use v1 until they are
retargeted. The server must authorize access to a Scratch Space and pass its
opaque ID, pinned image, CPU, memory, capacity, Docker setting and Tenant ID
when Docker is enabled. The Runner creates one gVisor Pod and one PVC for that
ID. A quota-enforcing storage class with a `Delete` reclaim policy and a
controller deletion finalizer is required; a `Retain` volume is refused. Purge
is acknowledged only after the bound PV disappears. Preserve the Runner journal
across restarts; it records operation and volume identities and prevents replay.
A Runner restart resumes watching normal commands and Python sessions in the same
Pod, including their saved output. Saved output counts against the Scratch Space
disk; if the disk is full, the output is marked incomplete. Docker-mode commands
become interrupted with an unknown outcome; they can still be stopped.
Time-limited Background commands can recover a signed terminal result in either
mode.

Scratch Space patches reserve their idempotency key before dispatch. The Pod
helper records the result on the Scratch Space PVC. When the server retries a
pending request, it looks up the original result and rechecks current authority
before returning it. If the result is missing, the server reports
`PATCH_RECEIPT_UNAVAILABLE` and leaves the file contents as found.

The Pod base copies the image filesystem into the PVC
on first start, then runs commands as root in that persisted root. The Pod
mounts the Scratch Space at `/work` and retains the `/scratch` mount for
existing commands. The copied system tree lives separately on the same PVC.
Installed packages survive Pod restarts. The Runner receipt reports `image_changed`
when the requested image differs from the image used to initialize the tree;
unknown legacy image identity also reports a change. Reset replaces the system
tree from the requested image and preserves `/scratch`. One inotify watcher
per Pod records System Changes as they happen: it watches each directory for
create, delete and close-write events, scans a newly created directory once,
and walks the whole tree only at Pod start or after an inotify overflow. A
record with one running command names its Run; overlapping commands produce an
`ambiguous` record listing the Runs. The log rotates at 64 MiB and keeps four
files; repeated observer failures write a gap line at most once a minute. The
observer cannot see metadata-only changes made without a watched event, and a
sudden Pod loss can lose the latest interval.

Foreground commands queue beyond the Scratch Space's configured command slots
(32 by default for a Node default space and eight for a named space). Python
sessions each start on their own Runner thread.
A Background start waits up to 25 seconds for the detached Pod supervisor to
report startup. One Runner thread per Pod polls Background results and saved logs
every five seconds. Each poll reads up to 256 KiB per process per stream and
4 MiB in total, then continues from the saved offsets. After three consecutive
failed polls, the watcher probes operations individually. Background shell,
Live preview and stdio MCP starts that hit `v2_processes` return
`pod_process_limit` with the effective limit. A watcher that cannot start records `watcher_start_failed`.

The foreground `maximum_seconds` profile ceiling may be set as high as 86400. The Runner's
command transport allows a further 180 seconds to collect the outcome.

To start a Background process, pass `background: true` and `timeout_seconds`
to `shell`. The Deployment's `background_maximum_seconds` defaults to 14400
and accepts values from 1 to 86400. A Tenant Administrator can set a lower
`background_maximum_seconds` alongside the Live preview limits at
`PUT /api/preview-limits/{tenant}`. Omitting this field preserves the current
setting. The server returns `BACKGROUND_TIME_LIMIT_EXCEEDED` and the effective
`maximum_seconds` when an Agent exceeds the ceiling.

The supervisor ends a command at its limit even during a Runner outage. The
Pod watcher sends a backup stop 60 seconds after the deadline. A time-limited
Background process keeps the Pod running until it ends or its
time limit elapses. A foreground command's `.left` process does not keep
the Pod: it stops with the Pod five minutes after the last command. Run
cancellation and Read Recheck revocation stop the Run's processes. Normal completion leaves its Background
processes running within their limits.

The process list retains terminal entries for seven days and includes
`stop_reason` when applicable. Reasons are `deadline`, `stopped`,
`run_cancelled`, `run_authority_revoked`, `pod_idle`, `pod_updated`,
`pod_reset`, `pod_lost` and `space_purged`. Set `notify_on_exit: true`
to deliver the exit status, exit code, stop reason and last 4 KiB of output
as a Task input. A closed Task retains the operation record.
Unsettled stops are kept while the Runner needs to confirm them. The Runner
retains terminal foreground command records for 24 hours and 15 minutes. When
its state volume has less than 1 GiB free, the Runner refuses new commands with
`runner_disk_full` and reports the free space and the floor. Set
`AIDASH_RUNNER_MIN_FREE_BYTES` on the Runner to change the floor (ADR 0153).

Python interpreters are per Run. Pass the last result's `session_id` as
`expected_session_id` when a cell depends on that interpreter's state. If that
interpreter has ended or its Pod was replaced, the Runner refuses the cell with
`SESSION_RESET`. Omit the expected ID on a new operation to rebuild state and
use the returned ID for subsequent cells.
Pods use the static Rust helper in the pinned base. The Runner accepts only
helpers of its own Pod helper protocol major, with any minor version, and
refuses receipts that carry no version. The server saves the first pending
deadline per Pod UID and returns it with lease confirmations. Replacing the
base waits for time-limited Background processes for up
to 24 hours. Set `execution.pods.baseApplyImmediately: true` in Helm or
`base_apply_immediately: true` in the Runner's Execution Pod configuration
for an urgent base update.

Admission gates user-image startup on a node guard which binds the Pod UID and
sandbox to host cgroup CPU, memory and pids limits. It independently checks
termination before a new writer starts. Normal-mode commands lose SYS_ADMIN,
NET_ADMIN, NET_RAW and SYS_CHROOT from all capability sets including the bounding set and
run with `no_new_privs`; admission runs a user process to verify this and the
guest process limit. The default v2 guest ceiling scales with Pod memory at one task
per 16 MiB, bounded between 32 and 128 tasks. An operator can override it with
`v2_processes` in the Execution Pod configuration. There is no service-account token. Network admission checks
the effective Kubernetes NetworkPolicies and probes a reachable peer Pod, node,
metadata endpoint and external destination, allowing only the Egress gateway.
It also verifies that a listener in the Execution Pod is reachable locally but
not from the admission canary.
It fails closed when its positive controls cannot be reached. On a cluster with
no metadata server, explicitly set `execution.pods.metadataServerAbsent: true`
(or `--metadata-server-absent` in the setup script) to omit only that positive
control; the metadata isolation probe and other controls remain required. Network probes
currently require IPv4. The CNI must enforce policy against raw and spoofed
packets; Docker-mode admission also runs raw packet negative controls.

In Docker mode, guest root can leave the chroot and modify PVC bookkeeping;
the change log and reset are best-effort. Command results use the controller
exec stream. For time-limited Background work, the supervisor also signs its
saved terminal result so it can be read after a Runner restart.

Docker mode requires a separate gVisor RuntimeClass with `net-raw` enabled and
is restricted to nodes labeled and tainted for that Tenant. User processes retain
SYS_ADMIN, NET_ADMIN and NET_RAW inside gVisor and `/var/lib/docker` is tmpfs.
A guest root with SYS_ADMIN can change or bypass the guest PID limit, so that
limit is best-effort in Docker mode. The enforced boundary is the Sentry's host
cgroup CPU, memory and pids limits, verified by the node guard and inaccessible
to guest root. A fork bomb can exhaust resources on the Tenant-dedicated nodes;
it does not acquire resources reserved for another Tenant's nodes.

To enable the v2 controller in Helm, configure `execution.pods.enabled`, a
trusted digest-pinned `helperImage` built from the `pod-base` target of
`runner/control.Dockerfile`, `storageClassName`, and the private IP
`proxy.endpoint`, `proxy.namespace` and `proxy.podSelector`. Update the Runner
and its pinned helper image together when rolling out the node-derived process
limits. Existing admitted Pods can retain their legacy helper while they drain.
Set `allowDocker`
only after provisioning the separate Docker RuntimeClass and Tenant-dedicated
nodes. The controller performs a disposable admission test before serving v2
requests and reports a typed failure if prerequisites or cleanup fail. For a
local kind installation, `setup-capability-runtime.py --execution-pods` accepts
`--helper-image`, `--storage-class`, `--proxy-endpoint`, `--proxy-namespace`
and one or more `--proxy-selector key=value` arguments; `--allow-docker` is
optional. Provision the enforcing storage class and Egress gateway separately.

For a disposable single-node kind rig, TopoLVM can provide the required fixed-size
filesystem and CSI deletion finalizer. Create a dedicated loop-backed LVM volume
group on the kind node, install TopoLVM with a device class for that group, and
use an ext4 StorageClass with `reclaimPolicy: Delete` and
`volumeBindingMode: WaitForFirstConsumer`. The #714 rig used TopoLVM chart
17.3.1, a 20 GiB sparse loop file and `spare-gb: 0`; its 1 GiB probe passed
node-guard capacity validation and the Runner's deletion-finalizer check, then
the PV disappeared after PVC deletion. In this kind node, udev is not running;
LVM needed `activation/udev_sync = 0` and `activation/udev_rules = 0` to create
device nodes itself. These are node-wide settings, so use this procedure only
on a dedicated node. This kind result is not a substitute for the required
real-cloud-disk proof before production enablement.

`scripts/setup-capability-test-pods.sh` creates the volume group with
`scripts/kind_scratch_volumes.py`, installed in the node as
`/opt/aidash/kind_scratch_volumes.py`. Loop devices and device-mapper tables are
kernel state of the Docker VM: an engine or VM restart detaches them, and a loop
device number can later belong to another node's file. The tool therefore
records each backing file's path, size and PV UUID, and the volume group's UUID,
in `/var/lib/aidash-scratch-volumes.json`. The `aidash-scratch-volumes` unit runs
`restore` before kubelet on every node start. It reuses or attaches a loop device
only for a file whose LVM label matches the record, limits LVM to those devices,
activates the group and creates its device nodes. When a file is missing, resized
or carries another label, it creates and detaches nothing, writes the reason to
`/var/lib/aidash-scratch-volumes.status.json` and lets kubelet start; volumes stay
unavailable until the cause is fixed and `systemctl restart aidash-scratch-volumes`
verifies again. TopoLVM's `lvmd` and `node` Pods crash-loop while the group is
inactive; after the unit verifies, delete them so they start now instead of after
the crash-loop backoff. Until the `node` Pod registers the `topolvm.io` driver
again, mounts fail with "driver name topolvm.io not found". Add capacity only with
`kind_scratch_volumes.py grow FILE BYTES`; a file added by hand is not in the
record, so the next restart refuses the whole group.

When the storage driver leaves a claim unbound for 120 s after the scheduler
selects its node, the Runner reports `volume_unprovisionable` instead of waiting
for the 300 s startup gate. Startup admission also writes, flushes and reads back
16 MiB on its disposable volume. Before starting rig work on a long-lived
cluster, run `scripts/check-rig-scratch-storage.py` with a fresh `/v3/health`
reply. It refuses unless the node verified its storage in the current VM boot,
a new 1 GiB claim binds, takes a 16 MiB write and is released within 120 s each,
and the Runner reports admitted Execution Pods. It repairs nothing.

Known limits of this runtime, which no tool uses yet. Keep it disabled in
production until wave 2 of #697 has verified it on a real cloud disk:

- Docker mode has no boundary inside the Pod. A user process keeps `SYS_ADMIN`,
  so it can attack the trusted supervisor, the admission probe and the result
  framing nonce. Only the Tenant-dedicated node and host limits contain it. Do
  not trust Docker-mode admission evidence or result frames against a malicious
  user.
- The image-root init container still runs the helper loader against the Tenant
  image, whose `/etc/ld.so.preload` is honoured. Such code runs without mount
  capabilities and sees only its own `image-root` subPath, and the controller
  refuses a symlinked root before `chroot`.
- Admission, the default guest process ceiling and full-disk recovery passed
  on kind with gVisor and a quota-enforcing TopoLVM PVC. A real cloud disk
  remains a production enablement prerequisite.
- Images that need more than the fixed startup deadline to pull and copy fail.
  There is no progress-based extension (F12).
- Change tracking scans the system tree, with the associated cost and fragility
  (F20). Changes made while no command is tracked have no change-log entry (F31).
- Loader-related image environment variables blanked during initialization cannot
  be restored to guest commands (F24).
- `/v1/activity` does not report v2 work (F27).
- Enabling v2 labels a created sandbox namespace privileged, removing the API
  server's restricted admission check for v1 Pods. Their specs remain hard-coded;
  the label is rendered only with `createNamespaces: true` (F33).

Phase 4 of #697 must resolve the Docker-mode trust boundary and init loader
issues (F7, F8, F10), including the Docker user probe failure, before Docker
mode is used. Full-disk and admission evidence on a real cloud disk is required
before production enables Execution Pods.

## Reproduce the runtime gate

Requirements: Docker, Python 3 and the repository's Rust toolchain. The wrapper
downloads checksum-verified kind, kubectl and Helm into its own ignored directory.
It creates a dedicated cluster and explicit kubeconfig, chooses a loopback port,
runs the real PostgreSQL/NATS and isolated-runtime acceptance suite, and removes
its own cluster on exit:

```sh
scripts/test-capability-cluster.sh
```

Logs are under `private/core-runtime/<cluster>/evidence/`. Only that directory is
suitable for sharing. Its sibling `private/` contains the runner credential and
kubeconfig and must not be published. This runtime gate runs manually outside
CI and is not a prerequisite of `CI Success`.

For an interactive acceptance installation with existing Docker/kind/kubectl/Helm:

```sh
python3 scripts/setup-capability-runtime.py \
  --name aidash-core-demo --directory /tmp/aidash-core-demo --port 18969
python3 scripts/start-capability-runner.py /tmp/aidash-core-demo
```

In another terminal:

```sh
AIDASH_CAPABILITY_PROFILE=/tmp/aidash-core-demo/profile.json \
AIDASH_RUNNER_TOKEN_FILE=/tmp/aidash-core-demo/token \
  scripts/test-capability-runtime.sh
```

The setup script refuses an existing cluster or state directory. It does not
modify the default kubeconfig. Its enabled profile is an explicit acceptance
installation, not a production rollout policy.

## Rollout and rollback

Without `AIDASH_CAPABILITY_PROFILE`, admission defaults to disabled and core
reconciliation workers do not allocate database pools. Agents receive no implicit
Sandboxed tools; approving and binding a Sandboxed bundle is explicit. An explicitly configured profile with
`admission: false` keeps reconciliation running for rollback. Production
whoever runs the Deployment must provision the trusted controller, persistent private
journal/object storage and equivalent
node isolation before setting the profile path on the API and Worker services.
The runner token is referenced by environment-variable name in the profile;
secret bytes belong only in the trusted services' environment.

1. Apply the content-store migrations while admission is disabled. This
   undeployed cutover discards the previous UUID objects and their retained
   references and resets Working Area manifests. It deletes Thread Attachment
   rows with original or WAV object IDs and `reference`, `transfer_in`,
   `transfer_out`, `collaboration`, and `cleanup` records that can name those
   objects. Inline-only attachments and unrelated records remain. Reversal restores the legacy schema but discards content-store objects and
   rows that name them; restore a pre-cutover backup to recover data.
2. Run admission and the runtime gate against the deployed isolation profile.
3. Approve the exact Sandboxed bundles in the Tenant. Register explicit Skill or
   reference Sources, create a Binding-only version of a selected Agent and
   approve that exact Registry version. Saving configuration does not grant
   execution or file permissions. Follow the [drained fleet rollout](registry-capabilities.md#drained-fleet-rollout-and-rollback).
4. Test with a tenant subject credential. A Deployment Administrator holds no Tenant authority and
   reaches no users' private working files or originals (ADR 0102).
5. Expand Agent/catalog/policy scope explicitly only after the acceptance and
   Binding and isolation evidence passes.

The allocation-receipt journal introduces a breaking format change. The supported
format includes the root `instance`, the `allocation-journal` initialization
anchor, and the independent `allocations/` subjournal with its matching `instance`
marker. Pre-allocation journals are unsupported; there is no automatic migration
or supported in-place upgrade from that format. Under an existing runner instance,
a missing anchor or allocation subjournal cannot be distinguished from evidence
lost after initialization, so startup fails closed.

Preserve the original journal, operation records, working objects and available
provider evidence for investigation and manual reconciliation. Do not delete the
journal, reset the runner instance or create replacement allocation markers to
make startup succeed. Missing historical Tenant attribution or provider start/stop
evidence must not be guessed or converted into fabricated usage receipts.

To roll back, restart API and Worker services with the same profile and storage
paths but `admission: false`. Keep the controller and reconciliation workers
running. They stop active operations and warm interpreters, deny new outbound
work/transfer publication, and retain operation journals, receipts, files and
recovery controls. Observe termination and reconciliation states before stopping
the services. Re-enabling admission requires an explicit new Python session
acknowledgement; historical Python code is never replayed to rebuild memory.
Do not down-migrate or remove storage to disable the feature.

## Working Area storage

Working Area objects use SHA-256 content addresses. A Tenant has its own blob
namespace; its Working Areas, retained File versions, receipts and recovery
snapshots can refer to the same bytes without storing or charging them twice.
Each publication creates an immutable Area revision. The current revision and
revisions protected by an active retention hold remain available; the sweep
removes other superseded revisions. A transfer or sharing receipt retains the
File versions it identifies until the receipt record is removed; a recovery
snapshot keeps its versions until it expires or is released. Reclamation
removes bytes only after all references are gone.

Receipt records have no automatic retention or removal policy. Their referenced
bytes remain charged to the Tenant until the records are removed, including
after the associated Working Area is deleted.

The capability profile's `storage` path is a private, persistent local staging
and ownership-intent directory. With the default `blob_storage` setting it is
also the object-store root: Tenant-specific directories contain
`sha256/ab/cd/<digest>`. API and Worker processes sharing a store must also
share the staging and intent directory so recovery can reconcile interrupted
uploads. Keep this directory writable only by the trusted services.

To select a cloud bucket, add one of these objects to the profile:

```json
{ "blob_storage": { "type": "s3", "bucket": "aidash-blobs" } }
```

```json
{ "blob_storage": { "type": "gcs", "bucket": "aidash-blobs" } }
```

The S3 adapter uses the standard AWS environment configuration for region,
credentials and an optional compatible endpoint. It requires atomic
copy-if-absent support through conditional multipart completion. GCS uses
application-default credentials. Give the trusted API and Worker identities
permission to read, write, copy and delete objects in the selected bucket.
Configure a bucket lifecycle rule to remove abandoned multipart uploads and
stale `temporary/` objects after an appropriate recovery interval. Credential
material belongs in the service environment, not the profile.

Retained usage counts each Tenant's distinct blob once, including content kept
by revisions or recovery. In-flight transfer and upload reservations are
accounted separately. Identical bytes in different Tenants remain physically
separate. Tenant purge removes committed and orphaned blob keys, temporary
keys, and local upload intents.

The Execution Pod receives the command as an argument. Its 64 KiB input
ceiling (`COMMAND_BYTES`) is half of Linux's `MAX_ARG_STRLEN` of 128 KiB on
4 KiB pages, so the command still fits one argv string when it travels
base64-encoded. It follows the kernel and is not a setting.

## Activity polling

Every successful `GET /api/events` response returns a `cursor`. Use it as
the next `after` value even when the page is empty or `partial` is false.
When `partial` is true, another page is available immediately.

## Initial ceilings

| Resource                               | Default                                                        |
| -------------------------------------- | -------------------------------------------------------------- |
| CPU / memory / processes               | 2 CPUs / 2 GiB / 128                                           |
| Working files / temporary scratch      | 1 GiB / 256 MiB per area                                       |
| Retained objects (Tenant storage)      | Unset (no limit); see [Capacity limits](#capacity-limits)      |
| Ordinary / maximum execution           | 120 / 600 seconds                                              |
| Package installation                   | 300 seconds                                                    |
| Idle interpreter                       | 30 minutes                                                     |
| Inline read / search page              | The model's window / 8, 16 KiB to 1 MiB                        |
| Command input                          | 64 KiB, half of Linux `MAX_ARG_STRLEN`                         |
| Search slice                           | 5 seconds, then a cursor (`file_search_seconds`)               |
| Captured operation / broker output     | 8 MiB, with bounded continuation                               |
| Run permission grant                   | At most 1 hour and no later than Run termination               |
| Pending approval / uncommitted staging | 24 hours                                                       |
| Cleanup recovery                       | 7 days                                                         |
| Reference set                          | No cap on files, size, pages or text; Tenant storage bounds it |
| Extraction of one PDF page             | 30 s; a page over it is skipped and listed in `skipped_pages`  |
| Shared snapshot                        | No count or size; Tenant storage; 4 MiB transfer chunks        |

Working storage cannot exceed the 1-GiB runner export ceiling.
The profile can lower applicable ceilings. Agent input cannot raise them. Disk
and process enforcement is probed rather than inferred from manifest settings.

The profile's `limits` object (`ContentLimits`) and `retained_bytes` were
removed by #1168 (ADR 0146 amendment). A profile that still names them starts,
and startup warns once that they are ignored. Their limits now follow a
resource or are Deployment settings:

- `read_bytes` and `search_bytes`: one `file_read` call or one search page
  returns at most the model's window / 8 in tokens, converted with the
  harness's token estimator, between 16 KiB and 1 MiB. That is also the
  default. Results keep `next_offset` and `truncated`; a search page keeps
  `next_cursor`. A call outside a Run gets 16 KiB.
- `search_matches`: removed. A page holds what fits its bytes; the Runner
  answers at most 500 matches per page and the cursor continues, in line and
  path mode alike.
- `search_seconds`: a search runs for one slice of `[deployment]
file_search_seconds` (default 5, at most 20, inside the Runner's 30 s file
  call) and then returns what it found with a cursor. It no longer refuses.
- `command_bytes`: 64 KiB, half of Linux `MAX_ARG_STRLEN`, so a command that
  travels base64-encoded in one argv string still fits.
- `patch_bytes` and the 4,096-precondition cap: removed. The model's output
  limit bounds a patch.
- `share_files`, `share_file_bytes` and `share_bytes`: removed. The sender's and
  receiver's Tenant storage bound a transfer, which moves in 4 MiB chunks; the
  receiver refuses with `STORAGE_QUOTA` when it reserves the transfer. Its
  `prepare` and `commit` replies advertise `free_bytes`, what its Tenant
  storage has left (absent without a limit), and `thread_message` shows it to
  the sending Agent as `home_free_bytes`.
- `reference_*`: removed (#1168 decision 5). Tenant storage bounds a Reference
  set, and extraction gives each page 30 s.

## Capacity limits

A limit on a cost or capacity the Deployment pays for is a Deployment setting
with a per-Tenant override, and only Deployment Administrators set it. Unset
means no limit (ADR 0146 amendment).

| Limit                     | Where it is set                                                 | Refusal                                   |
| ------------------------- | --------------------------------------------------------------- | ----------------------------------------- |
| Tenant storage            | `PUT /api/capacity-limits/deployment` or `.../tenants/{tenant}` | `STORAGE_QUOTA`, naming usage and limit   |
| Scratch Space ceiling     | The same API, then `[deployment] scratch_capacity_bytes`        | Settings over it are refused when changed |
| Local object store volume | `[deployment] object_storage_full_percent` (default 90)         | `object_storage_full`, naming the volume  |

`GET /api/capacity-limits` lists the Deployment's row and each Tenant override.
A Tenant's value comes first, then the Deployment's row, then the
`[deployment]` file; a change names the `expected_revision` it was made against.
`DELETE /api/capacity-limits/tenants/{tenant}` returns a Tenant to the
Deployment's limits. A lowered Scratch Space ceiling never shrinks an existing
volume. A volume the cluster cannot provision is refused with the cluster's
own reason (`volume_unprovisionable`); the Runner's `max_capacity_bytes`
(Helm `execution.pods.maxCapacityBytes`) is unset by default.

The object store volume is measured with `statvfs` on the store's own
directory, so put Local object storage on its own volume: on a shared host
disk, other work fills the percentage.

Files arrive through resumable uploads (tus 1.0, [ADR 0168](../adr/0168-uploads-use-tus-1-0.md)):
`POST /api/uploads` with `Upload-Length` and `Upload-Metadata` (`filename`,
`filetype`, `sha256`), then `PATCH` bodies of at most 16 MiB at the offset
`HEAD` reports. The 16 MiB protects API memory: 128 concurrent requests × 16 MiB
is the 2 GiB API memory limit (#1117). When the last byte arrives the server
assembles the parts and checks the `sha256`; a mismatch removes the upload with 422. An unfinished upload is removed `[deployment] upload_expiry_seconds` (24 h by
default) after its last part, and until then counts against Tenant storage.
`POST /api/references` with the upload's id makes it a Reference file.
Bounded management pagination is a protocol framing limit. A Reference set has no count, size, page or text cap (#1168): the
Tenant's storage bounds its files.

The working-file byte ceiling includes received files. These read-only mounts
reserve capacity from the writable `/work` volume and from every export,
including Shell recovery and persistent Python operations. Filling the writable
allowance therefore keeps the combined manifest within the same ceiling used
when publishing results. Reference files use none of this capacity, because no
Pod receives them.

## Reference sets

A Reference set is all the Reference files one Agent version can read, across
every Source it binds. It does not enter the model's context. Each request says
only how many files there are. An Agent lists their paths with `file_search` in
`path` mode and an empty query under the `references` scope, and reads them with
`file_read`. Neither tool reaches a Pod or the runner. Shell and Python do not
see Reference files. An API client can copy one into the Working Area with
`POST /api/executions/{id}/files/materialize`. An Agent tool for this arrives with the
copy tools of #697.

A Source gives each file a relative `path`, shown to the Agent under
`references/`. Two entries with the same path in one Agent version are refused
at registration, across Sources too. Registering a Source requires being able to
read every file it binds.

Whoever may run an Agent version can have that Run read the Reference files of
its approved Sources, and the Agent needs no `reference.*` action (ADR 0114).
Direct download stays with the uploader, through both the reference and the
working-area routes. Revoking a file is not limited to its uploader: any subject
the Tenant's policy grants `reference.delete` can revoke it, and one the policy
refuses gets 404, as for a missing file. `GET /api/references/{id}/revocation`
gives such a subject the revision and state to revoke with, never the content.
For a Source version with bound Reference files, `GET /api/registry/versions`
includes a `reference_revocations` list with each file's `may_revoke` flag and,
when true, its current revision.
For a Source visible on the selected Node, Source details read the same hints
from `GET /api/registry/{id}/{version}/reference-revocations?node={node}`. This
read uses the Source's Catalog Approval and the caller's `registry.read` on the
Source. The Registry versions list requires its collection permission.
The advisory flag comes from an unaudited policy check. The revoke request
checks the current policy and the expected revision.
Revoking one file refuses new Runs of every version that
binds it, and the error names its path. A Run that already holds the set stops
reading a revoked file too: `file_read` and the copy refuse it, `file_search`
skips it, and the set's other files stay readable. `file_share` refuses a
Reference file, so no other Agent can keep a copy past its revocation.

`POST /api/references` takes a finished upload, with an optional `path` for its
place in a Reference set, and answers with the Reference and an `attachment`
entry that can be pasted into a `reference_attachments` Source. The same person
adding the same content gets the existing Reference (`reused`), unless it is
revoked or expired. Taking the same upload again answers with the same
Reference. The request creates no Source, because a Source needs approval.

The server decides how a file is read from its content, not its declared type.
UTF-8 text without NUL is ready at once, with no Pod, and Agents read the
original. A file starting with `%PDF-` or `PK` goes to the sandboxed parser.
Anything else keeps its original and is marked `unsupported`.

The parser extracts a PDF page by page with pypdf and writes the text to one
`.extracted.txt`, a form feed (`\f`) between pages, so page N is always the
Nth segment. The server fetches that file from the Runner in 4-MiB parts and
stores it; neither side holds a whole book's text. Each page has 30 s. A page
over it is skipped, its slot says so, and its number is listed in
`skipped_pages`. A short first operation counts the document's pages, slides or
sheets (a sheet or Word document also counts one per started MiB of its XML);
the extraction then gets 30 s for each plus a fixed 120 s to open the document
and read its outline, so a 630-page book needs no setting. The Runner
accepts that computed time beyond its own `maximum_seconds` for a document
operation that declares its page count. A PDF's top-level bookmarks (title and
page) are kept with the extraction for a Reference Document's table of
contents; an outline over 1 MiB is left out of the record, which says so. Word (`.docx`) and PowerPoint (`.pptx`) files are extracted as well
as Excel, for Drive indexing. The same extractor serves Reference files, Drive
indexing and Reference Documents.

The original is staged on the Runner's state volume and mounted from a
disk-backed volume in the sandbox, never from memory, so a document's size is
bounded by disk. A stage that would pass 90 % of the Runner's state volume is
refused as `runner_disk_full`, naming the volume and its usage; the Reference
shows it in `extraction_reason`. Retries start after 10 seconds and double up to
five minutes, keeping the extraction identity. Compare the logged device and
journal path with the expected mount using `df -P` on that path inside the Runner.
Check the usage threshold, incoming bytes and largest staged input in the refusal
log before freeing space on the reported volume. When the Runner has lost its record
of an extraction, for example after it lost its state volume, the server sends the
extraction again under a new operation ID. `extraction_attempt` and the screen
show which of three attempts runs. After the third loss the Reference fails with
`runtime_lost`; its original stays downloadable. One-shot operations (counting,
Drive and Reference Document extraction, page images) are removed from the
Runner once their result is collected and their sandbox is gone.

A PDF page with fewer than 16 non-whitespace characters is marked in the
extracted text, such as `[Page 3: no text]`, and listed in the reference's
`pages_without_text` and on screen. A PDF where every page lacks text is
`non_extractable`. Adding it is not refused, because a page may hold only a
figure.

Use `file_read` 1.3.0 with `representation=page_image` to see a selected location
in a PDF, DOCX, PPTX or XLSX. The caller identifies a Thread Attachment by its
`attachment_id`, a Drive File by its Drive location, or a Reference file or
Reference Document by its file ID and scope. PDF and Word use a one-based
page number. PowerPoint uses the editing order and requires
`visual.include_hidden` to open a hidden slide. Excel accepts `visual.list_sheets`
to discover visible sheets, then `visual.sheet` and either a printed page
number or an A1 `visual.cell_range`.

The Runner opens Office files in LibreOffice, exports PDF and draws the
selected location with Poppler. Word page breaks follow the fonts and layout
available in the Runner. A model without image input receives a bounded text
excerpt from the location when extraction is possible. An image-only page
requires image input. The reading Tenant owns each cached image, keyed by
the original digest, location and resolution. Object reclamation releases
the image once it has gone unused for the Deployment's `recovery_seconds`.

Drive indexing streams a document's extracted text, and a text file, in parts:
once to estimate the embedding cost and once to embed, holding one part and one
passage at a time. Each Drive file shows its index state (`indexed`,
`waiting`, `not_indexed`) and the reason, such as waiting for a Runner to
extract it. An image over 32 MiB is not indexed, because it is sent to the
embedding model whole, and its file says so.

## Files, references, Skills and packages

A working area belongs to an authorized subject, home/thread/thread and Agent.
Different subjects using the same thread and Agent have separate areas.
Follow-up Runs by the same subject share files in admission order. Queue adds a future Run; steer
addresses the expected active Run; stop bypasses ordinary queued work. Python
variables live only in the currently acknowledged interpreter. Saved files have
independent immutable identities and remain after an idle or authority reset.

Search returns scope, file digest and source locations. File continuations bind
the area revision; patches require exact preimages and publish one complete
revision. Unchanged execution exports reuse their immutable objects; publication
marks superseded working objects for durable reclamation after commit. Outputs
and independent recovery copies retain their own lifetimes. Binary original references stay private and read-only. Python edits a
separate working copy. PDF encryption, unsupported formats, malformed content
and non-extractable content are explicit extraction states.
Searching a specific non-UTF-8 file returns `REPRESENTATION_UNAVAILABLE`.
Scope searches report such files in a bounded `unavailable` list while searching
the remaining text representations. Individual matches exceeding the configured
page budget return an explicit error instead of a non-advancing cursor.
The original remains downloadable by its authorized owner once the upload
became a Reference file. OCR, formula recalculation and universal format preservation are not
provided.
The desktop browser download flow accepts files up to 128 MiB and verifies their
digest incrementally. Inline image preview is limited to 16 MiB; these browser
limits do not remove an authorized original from storage.
Extraction requires the current deployment resource profile to match its
admission probe. A mismatch reports `runtime_unavailable` and waits for repair
without dispatch. The parser's standard output carries only a small summary;
a truncated or malformed summary is recorded as `extraction_failed` and
acknowledged without leaking the runner payload.
Disabling admission also cancels pending or live reference extraction; it never
starts a queued parser. The original remains available with `admission_disabled`.
Acknowledging completed, failed or cancelled extraction releases the runner's
staged payloads. Python result acknowledgement also releases copied inline images.

Direct Skills use immutable directory manifests. Discovery reveals bounded
metadata; loading brings the chosen instructions into the model request, and
other files are read on demand. Name collisions use distinct identities. Loading
instructions does not execute scripts. Existing Registry Skills remain readable
through their exact old identities and authority.

Under the legacy Exposure policy, `skill_list` lists the Run's pinned direct
Skills. A Run with a Working Area and no direct Skill configuration gets an
empty list. Registry Skill Bindings contribute instructions to the model
request and use `skill_read` with the exact Registry identity for packaged
files. For direct Skills, `skill_load` marks the Skill loaded in the Run's
Skill record.

Under `deferred@1`, direct and Registry Skills become Discoverable capabilities
with `skill_` Model aliases. The model finds them
with `capability_search` and loads their bodies with `capability_load`. A loaded
body stays resident in later requests (evicted only during emergency provider
overflow recovery after history and media reductions are exhausted). The load
state is kept only in the Run's `context.exposure`, never in the Skill record. `skill_asset_read` reads other packaged files by Skill alias,
digest and path under the same `read_bytes` bound, `next_offset` and `truncated`
contract; binary files return metadata only. Direct Skills are not Discoverable
in remote Runs. See
[deferred capability exposure](registry-capabilities.md#deferred-capability-exposure).

The outbound broker enforces configured HTTPS origins, public DNS/IP checks,
per-hop scope and bounded responses. Code in an Execution Pod reaches the
outside only through its proxy to the Egress gateway; Runner `shell` and `verify`
operations have no network. The Scratch Space proxy integration is described in
[Tenant Secrets and sandbox egress](../tenant-secrets.md#scratch-space-proxy-integration).
See [Operating the Egress gateway](egress.md) for process startup, monitoring,
and dedicated outbound addresses.

An approval binds the original requester, invocation, targets and current policy;
upper-policy denial cannot be approved away. Authenticated services belong in
separately configured integrations. Never copy their tokens into Python, Shell,
Skill scripts or package requests.

Git repositories can be cloned through an approved Egress gateway service; see
[GitHub repository access](../tenant-secrets.md#clone-a-github-repository).

Additional Python dependencies use explicitly authorized, hash-pinned wheel
objects fetched by the broker from permitted package origins. Installation is
offline in the sandbox, with no dependency auto-download or source build. It
changes only the Agent overlay, records the resolved manifest and resets Python
memory explicitly. Packages are not automatically reinstalled after environment
loss. The complete package tree and manifest are staged together, then atomically
exchanged with the old overlay. Process death during publication or old-tree
cleanup leaves either the old or complete new package set available.
If retained storage fills after an operation executes, its poll result exposes
`STORAGE_QUOTA`. The old file revision stays intact and the runner's result is
retained. Restore capacity to reconcile that same operation ID; submitting the
operation again does not reinstall packages or repeat code.

Line searches show `truncated: true` on a match when the line exceeds the 2,000-character
snippet limit.

### Working Area export restrictions

After each shell command or Python cell, the runner exports `/work` as the next
Working Area revision. It never follows links and never accepts aliases, so it
refuses to export:

- a symbolic link, such as the `node_modules/.bin` links npm writes;
- a hard-link alias, such as the files pnpm links from its store;
- more bytes than the configured Working Area quota leaves writable;
- a directory or file whose name is not a printable relative path, or a special
  file.

A refusal fails only that operation, with the tool error
`WORKING_EXPORT_REFUSED`. Nothing is published, so the Working Area keeps its
previous revision and stays usable, and the Run continues. The error message
names the reason, the first offending relative path and, for a quota, the limit.
For example: `symlinks are not supported in /work:
tools/node_modules/.bin/sha.js; use npm install --no-bin-links, or keep
dependency trees under /tmp`. Its `details` carry the same `reason`, `path` and
`limit` fields. The command's output stays readable. A refused Python cell also
resets the interpreter, because its memory no longer matches the published
files. Remove the offending files, install with `npm install --no-bin-links`, or
keep dependency trees and build output under `/tmp`, which is never exported
and is bounded by the temporary-storage ceiling.

## Sharing and cleanup

Deleting a shared thread requires file choices only for the caller's areas.
Other subjects' private files stay unchanged and remain available through their
own settings; conversation deletion does not grant authority over those files.

Sharing selects exact file IDs/digests and one recipient node/Agent/version/thread.
Both disclosure and receipt authority must permit it. Private-input restrictions
follow derived working files, including after copy or rename. Local and remote
recipients own independent immutable inputs and can materialize their own working
copies. Source edits or cleanup do not recall already received information.
Local receipt requires the exact Agent version admitted in the destination's
current generation; a historical Run cannot authorize a newly restored area.

Remote transfer negotiates `file-transfer/1` using explicit mapped subject
identity. Legacy peer authentication alone is insufficient. Prepare reserves
quota, chunks remain invisible, and commit rechecks authority and all digests
before publishing a durable receipt. An uncertain sender reconciles the same
transfer ID; successful upload without the recipient receipt is not delivery.

File management stays under settings and in the existing thread. Keeping files
is the default. Reversible cleanup verifies a recovery snapshot first; a failed
snapshot leaves active files intact. Irreversible deletion requires a separate
revision-bound confirmation and removes only that area's managed copies and
preimages. It preserves originals, published artifacts and independently owned
received copies. A live writer must be proven stopped before cleanup. Partial
deletion remains `cleanup_failed`; use **Reconcile cleanup** to retry the same
intent. If another operation holds a blob lock, deletion stays `deleting` and
the cleanup worker retries it on a later sweep. Deleted threads leave retained files accessible to current authorized
owners through settings; restoration creates a new thread binding, not old
messages or old authority.
Choosing **Keep** for an existing recovery snapshot converts it to retained
storage without expiry. Restoration rechecks the current working-byte limit
before copying or reattaching files. Authorized file administrators can restore
another owner's area subject to current thread, source and restoration policy;
the original ownership remains unchanged.

## Requirement evidence

`core-capabilities-evidence.json` maps R01–R18 and AT01–AT29 to executable
assertions. A mapping alone is not a passed result. The cluster gate writes
`source.json`, `runtime-admission.json`, `runtime.log` and `result.json` into its
public evidence directory. Missing tests, failed tests, missing admission or
source changes during the run fail the evidence gate. The source record contains
the Git commit, dirty flag and a digest of tracked and untracked source files;
it never identifies an uncommitted test as proof of the base commit alone.
`runner-recovery.json` records an actual controller SIGKILL, repeated deployment
admission and journal recovery. A destroyed fixture Pod with unavailable node
evidence must remain uncertain, while an observed completed operation returns its
saved result exactly once. Missing recovery proof also fails the gate.
`controller-tests.log` covers failure of either admission probe before any
journaled work is resumed and complete, idempotent result-payload acknowledgement.

The browser job retains its Playwright report and `browser-result.json`.
Browser fixtures validate interactions and accessibility; the runtime journey
uses a scripted provider, real PostgreSQL/NATS, real gVisor Shell/Python and two
separately stored nodes. It transfers Python's output and verifies the recipient
copy after the sender's completed cleanup. Network tests use public HTTPBingo
fixtures (no credentials) to test real HTTPS redirects and revocation while a
response is pending. Infrastructure failures remain failed evidence.

Subject-scoped remote thread execution uses durable source grants and
receiver admissions, with independently rechecked policies at both nodes.
It has no legacy-offer fallback. The task dialog exposes status, pause/resume,
cancel and idempotent additional instructions. Remote thread Agents use the
thread tool set; core working-area capabilities require an explicitly
admitted local thread. Use the scoped file-transfer protocol to exchange files
between those local threads. Cross-node Bindings do not manufacture a local
conversation or authorize private working data.

### Execution Pod capacity and startup failures

Task Pods keep their Task Pod capacity as a limit but start with a 250m / 512 MiB
reservation. The Runner reads the Pod cgroup every 10 seconds and raises the
request when use is above 80 %, lowering it from the 10-minute peak after a
10-minute cooldown; the floor is 100m / 256 MiB and the request never exceeds
the capacity. A grow the node cannot fit now leaves the Pod running at its old
request (`PodResizePending` reason `Deferred`) and the kubelet retries when
capacity returns. An unschedulable Pod, a deferred grow, an eviction and an OOM
end are capacity waits: the Work Queue dispatches nothing new and halves its
concurrency until the wait clears.

The server reads the Runner's capacity metrics every 15 seconds. Use
`aidash_runner_capacity_sample_available` to check that the scrape succeeded.
`aidash_execution_pods_sampled` counts allocations with a fresh Command Admission
observation. `aidash_execution_pods_over_memory_threshold` counts those at or
above 80% memory. Idle Pods without recent commands have no admission observation.

`aidash_scratch_space_unavailable{reason}` counts spaces with a recorded startup
failure. `aidash_scratch_space_unavailable_seconds{reason}` reports the age of
the oldest failure of each kind. For mount or attach failures, inspect the PVC
and Kubernetes events for the current Pod UID. For an unauthorized image,
check the registry credentials. For a missing image, ask the Scratch Space
manager to select an available digest. A normal mount retry preserves the PVC.

`aidash_execution_pod_crashes_last_hour{cause}` counts observed exits.
After an OOM the next allocation starts with half the effective foreground
command cap, rounded down to at least one. It regains a slot every five
OOM-free minutes. After three OOMs in one hour, review the Space's memory
setting with its manager. With the Prometheus Operator installed, enable
`executionAlerts.enabled` for startup and repeated-crash alerts.

Deployment Administrators can open **Deployment → Outages** to see the Tenant,
dependency, number of waiting Runs, representative and next retry. A normal
dependency call elects the representative. If it stops responding, its lease
expires and another Run can take over. A successful Provider retry releases up to five waiting Runs. The next group
waits until every call in the current group succeeds or its Run leaves the wait.
A renewed Provider outage parks the remaining Runs again. Each resumed step rechecks its authority.

Use `aidash_outages_open{kind}`, `aidash_outage_runs_waiting{kind,reason}`
and `aidash_outage_oldest_seconds{kind}` to monitor incidents. Check
`aidash_outage_sample_available` for the freshness of the database sample.
With `executionAlerts.enabled`, a shared Outage lasting thirty minutes
also raises an alert. The metrics carry aggregate counts, and the
administrator endpoint carries the per-incident details.

The histogram `aidash_command_admission_wait_seconds` measures the first
queue-full refusal through the first journaled admission receipt. Commands
admitted immediately contribute zero. Runner journal times `running_at` and
`terminal_at` measure execution separately.

The Scratch Space allocation shows the recovery owner and reason. The Runner
does not reset a Pod on request. It answers `409 settings_mismatch`, and a
manager resets the affected Task Layer from the Scratch Space instead. If the
node is lost, the Runner waits five minutes and requires guard confirmation
that the old writer stopped. It allows normal Pod replacement for
non-host-pinned GCE PD, EBS and Azure Disk CSI volumes. Other drivers wait for
node recovery or operator verification.
