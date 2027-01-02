# Operate the Worker pool

Keep the server running even when the Worker Deployment has zero replicas.
The server reads PostgreSQL for `GET /api/scaling/worker-demand`. Restrict
access to the cluster with the KEDA token or a network policy.

## Configure KEDA

1. Inspect the rendered [Helm chart](../../deploy/helm/aidash). One KEDA
   `ScaledObject` must target the Worker Deployment. Set `minReplicaCount: 0`.
   Remove fixed Worker replica counts and independent Worker autoscalers.
   KEDA manages its own HorizontalPodAutoscaler.
2. Check the `metrics-api` trigger. Point it at the always-on server's
   demand endpoint. Set `valueLocation: "demand_slots"` and
   `activationTargetValue: "0"`.
3. Size the [database pools](database.md#size-the-connection-pools) for peak
   replicas. Allow for CPU, memory, and the connections each parallel tool
   call needs. A configured Slot count is an upper bound.

## Set the Worker lease

`AIDASH_WORKER_LEASE_SECONDS` sets how long a Run stays with a Worker that
no longer answers. The default is 30 and the least is 15. A Worker refuses to
start with any other value. It renews the lease at least every three seconds, and
a renewal waits while somebody changes the Tenant itself. Raise the value if Runs of a Tenant
with many busy Slots move to another Worker while theirs is still up. After a
crash, a Run then waits longer before another Worker takes it over.

`AIDASH_CHECKPOINT_RETRY_SECONDS` sets the retry window for transient Scratch
save failures before an internal Run waits or yields its Slot. The default
is 300 seconds, the maximum is 1800, and the window includes time spent waiting
for storage. Zero disables retries and allows up to 300 seconds for the single
attempt. Retries start after one second and double up to 30 seconds. A retry
never repeats the Agent's tool call. `AIDASH_CHECKPOINT_QUOTA_BYTES` sets the
maximum uncompressed file bytes in one checkpoint (default 1 GiB, minimum
1 MiB). Check Run Monitoring for the last saved time and any unsaved changes.
For a quota or file error, correct the files or the root `.archiveignore`
before the next save.

`AIDASH_EXECUTION_POD_IDLE_SECONDS` sets how long an idle Execution Pod stays
warm for the next execution generation of the same Run after a committed
checkpoint. The default is 300 seconds, and the supported range is 0 to 86400
(set `execution.pods.idleSeconds` in the Helm chart). Zero releases the Pod
immediately after each lease ends. The always-on server process drives idle,
resource-pressure, explicit-pause, and Run-end releases, so Execution Pods
return to the cluster even when the Worker Deployment is scaled to zero.

The Slots of one Worker process share one look at the database. It comes every
500 milliseconds, and at once after a signal. Only as many Slots go for a Run
as there are Runs that no other Slot of the process is about to take.

## Diagnose a Task that has not started

Read the demand endpoint from an authorized cluster client. A failed
request or a missing sample leaves demand unknown. Check server health,
PostgreSQL connectivity, trigger authentication, and KEDA events before
treating the pool as idle.

| Response field          | What to inspect                                                                                 |
| ----------------------- | ----------------------------------------------------------------------------------------------- |
| `ready_runs`            | New Runs and eligible requests for help after deduplication.                                    |
| `active_runs`           | Runs already executing.                                                                         |
| `due_duties`            | Due polls and events, including deadlines reached without new input.                            |
| `released_waits`        | Runs whose dependencies now allow work.                                                         |
| `expired_leases`        | Lost Workers whose Runs have reached their recovery deadlines.                                  |
| `undelivered_outcomes`  | Terminal outcomes ready for delivery.                                                           |
| `effective_ready_slots` | Usable capacity. Starting and draining Pods contribute none.                                    |
| `demand_slots`          | Demand KEDA uses after accounting for overlap, queue age, available Slots, and resource limits. |

Count each actionable unit once. Never sum the diagnostic counters to derive
demand. A Run waiting for a person or an external service releases its Slot.
An eligible request for help still counts at zero Workers. Scaling changes
capacity. The Task controls participation and its own concurrency limit.

## Drain or recover a Worker

Stop acquiring new steps before graceful shutdown. Let in-flight steps
finish or checkpoint, then return unused capacity. After abrupt loss,
wait for the execution lease to expire. A broker acknowledgement proves
only receipt. Check the Run's durable state and recover the same Run
under a new execution generation.

- Reject writes and cut off Egress for the old generation, including
  existing connections.
- Restore only that Run's latest valid Scratch checkpoint. Surface any
  gap since it was written. A replacement Run can read published
  Artifact versions and Board Messages. It cannot mount another Run's files.
- Recheck Work Claim ownership separately. A restart resets neither the
  five-minute lease nor the 30-minute continuous holding cap.
- [Reconcile External Operations](egress.md#reconcile-an-unknown-outcome)
  and settle each original attempt once. Never use a new lease to justify
  a second dispatch.

Run the [activation checks](worker-activation-verification.md) before release.
[ADR 0287](../adr/0287-scale-execution-capacity-independently-of-participation.md)
defines the demand and recovery requirements.
