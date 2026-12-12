---
status: accepted
---

# 0206. Execution Pods reserve what they use and keep their capacity as the ceiling

Decided on 2026-12-11 in the #1503 grilling.

Every Execution Pod used to request exactly its Task Pod capacity (2 GiB memory, 1000m CPU by default), so Kubernetes counted the full capacity against the node whether the Pod used it or not. A 16 GiB node held about six Pods by memory, and a GKE `n2-standard-4` about three by CPU. In books run 12 the seventh Pod stayed `Unschedulable` while the running ones sat mostly idle, and tool calls waited over 20 minutes. The Scratch Space budget counted the same capacity, so a Space ran at most eight Tasks. Nothing recorded why requests equalled limits.

## Decisions

- **The capacity stays the ceiling; the reservation follows use.** A Pod's limits are its Task Pod capacity and never change while it runs. Its requests, the Task Pod reservation, start small (512 MiB, 250m) and move between a floor (256 MiB, 100m) and the capacity with what the Pod's host cgroup reports: grow at 80 % of the reservation, shrink when the 10-minute peak is under half. Execution Pods are therefore Burstable.
- **Reservations move by in-place pod-level resize, requests only.** Kubernetes 1.37 changes a running Pod's requests without restarting it. The guest never sees a change, because its limit, and so the memory gVisor reports inside, stays where it started.
- **gVisor stays.** Moving the limit in place is not possible today: runsc applies an update only to the sandbox's root container, the guest's memory total is fixed at boot (gVisor #14409), and Kubernetes 1.34 refused resize of Pods with pod-level resources. Kata Containers can change guest memory both ways only on its maintenance-mode Go shim with QEMU virtio-mem and needs nested virtualization; #1505 evaluates it separately.
- **The Scratch Space budget counts the starting reservation.** It decides whether a new Pod may start; a running Pod's growth is not stopped by it.
- **A full node is a capacity wait.** An unschedulable Pod, a deferred grow and an eviction or OOM end are recorded as the Task's capacity wait. Work Queues then dispatch nothing new and halve their concurrency, and an evicted Pod is not recreated until the wait clears.

## Considered options

- **Keep Guaranteed Pods and lower the capacity.** Fits more Pods but caps every Task at the smaller size, including the builds that need 2 GiB.
- **Fixed small requests without resize.** Removes the cap but leaves the scheduler blind to Pods that really use their capacity, so a busy node overcommits silently.
- **Resize requests and limits together.** Needs a patched runsc and still leaves the guest's view stale on shrink.
- **Replace the Pod with a larger one when it fills.** Loses running Background processes and bumps the Pod generation, which is the churn #1503 also removes.

## Consequences

- Under real memory pressure the kubelet may evict a Pod. Eviction picks Pods using more than they request first, and a reservation that follows use keeps Execution Pods behind those.
- Nodes need Kubernetes 1.37 (kind `kindest/node:v1.37.0`, kind 0.33 or later; GKE 1.37) and the runner needs permission to patch `pods/resize`.
- `node_guard` reads each Pod's cgroup usage; the guest's own memory sample is no longer the input for sizing.
