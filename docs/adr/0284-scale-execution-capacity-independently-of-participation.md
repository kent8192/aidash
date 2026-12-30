---
status: accepted
---

# Scale execution capacity independently of participation

A Worker Pod provides several Slots. The pool handles steps from many
Runs. Commands that require isolation use separate execution environments.
A capacity change must preserve Task membership, Run identity, work already
published and outstanding costs.

## How much capacity to supply

Kubernetes scales the Worker Deployment down to zero when idle and back
up when work arrives. Use an external demand signal observable at zero
replicas. KEDA owns scaling for this Deployment, including activation
from zero. Do not configure a second independent autoscaler or a fixed
replica count alongside it.

Count ready and active work without counting the same Run twice. Consider
queue age, available effective Slots and CPU, memory and database headroom.
Support dynamic scaling from zero up to 1,024 concurrent Slots per Task
and cluster pool (`slotsPerPod * maxReplicaCount`), and size
`AIDASH_DATABASE_CONNECTION_BUDGET` for the configured Worker Slot ceiling
rather than clipping `demand_slots` to the `server` process's own local
connection pool. Configured Slots are an upper bound. A Pod waiting to
start offers no ready Slots. Work waiting for a person, an external
service or a Budget increase creates no demand until it can proceed.

The always-on server reads durable demand from the database and publishes
the external signal for KEDA. It stays available when there are no Workers.
Count new requests, due Duty events, resolved waits, expired execution
leases at their recovery deadlines and undelivered outcomes ready for
delivery. Recheck due times even if no new event arrives. No Worker has
to report a metric or enqueue the first step. Broker acknowledgement
alone cannot prove that a Worker finished a step. Missing telemetry
cannot establish that a pool is idle.

## Scale-in and recovery

Stop acquiring steps before a graceful shutdown. Finish or checkpoint
in-flight work and return unused capacity. On abrupt loss, recover the
same Run from the last durable state after its execution authority expires.
Reject late writes from an obsolete generation. Reconcile outstanding
effects and charges before retrying an operation.

A change in Worker count neither creates Agents nor retires them.
[Task participation](0280-agents-share-a-task-and-choose-their-work.md)
and [Work Claims](0283-work-claims-have-bounded-ownership.md) have their
own lifetimes.

## Checks

From zero Workers, test a new Task, a due Duty event, a released wait, a
recovery deadline following loss of a Pod after acknowledgement, and a
pending final delivery as the only remaining work. Each case must make
progress. Under load, observe scale-out and scale-in while a Task is active.
Reaching zero during a human wait must leave the Task resumable.
