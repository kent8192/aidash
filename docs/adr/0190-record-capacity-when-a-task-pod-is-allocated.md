---
status: proposed
---

# Record capacity when a Task Pod is allocated

[ADR 0210](0210-task-layer-storage-grows-with-use.md) amends the storage rule below. The Layer keeps its recorded ceiling across restores, and the Space counts its current allocation.

For [#1333](https://github.com/kent8192/aidash/issues/1333), the Deployment Administrator sets Task Pod defaults and permitted bounds. A Tenant Administrator can override CPU, memory and storage independently. Each setting resolves from the Tenant override, the Deployment default or the built-in default of 1 CPU, 2 GiB of memory and 20 GiB of storage. Administrators can see each effective value and its source. A change to the Deployment bounds that would invalidate existing defaults or Tenant overrides is refused with the affected settings identified.

Admission, Scratch Space accounting and Runner provisioning use the same recorded allocation. A Task keeps its allocation through Pod stop, restart and recovery of the same Task Layer. Retained storage counts at its recorded size until it is released. New Tasks use the current settings and can reuse a warm Pod in their Space when its image and capacity match. The Scratch Space budget remains separately configurable.

CPU is expressed in millicores through admission and Runner provisioning. Memory and storage are counted in bytes and displayed using MiB and GiB. Configuration validation reports when the execution environment cannot honor a requested allocation.

A Deployment Administrator sets defaults and bounds in the Deployment settings under
`[deployment.task_pods]`. A Tenant Administrator reads the effective allocation and
submits per-resource overrides through Tenant execution settings. The
`/api/tenants/{tenant}/execution-settings` response reports the allocation and each
resource's source. In a versioned update to that endpoint, omit `task_pod` to
preserve the overrides, or send an empty object to inherit all three resources.
A server or worker refuses a Deployment configuration that leaves stored Tenant
allocations outside the permitted bounds.
