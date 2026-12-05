# Scratch Spaces

Every Node has a persistent default Scratch Space. Threads, Duties and Subnodes share it. Runs executing for another Home use the receiving Node's default space. Anyone who may give work to the Node, and its administrators, may use the default space. Deployment Administrators have no Tenant authority to read spaces.

A person can create a named Scratch Space in the same Node and select it when opening a Thread, including a conducted request. Members and the creator can use it. The creator may clear or delete it. The Thread keeps its selection and shows the space to people with access. The Conductor cannot change the selection. The Threads of its team and any Subnode a Run creates use the same space as the Thread that started the work.

The default space starts with 8 CPU, 32 GiB memory and 500 GiB capacity. Named spaces start with 4 CPU, 16 GiB memory and 100 GiB capacity. Sent and received daily traffic allowances are optional and start unset. The allowed hosts start with common package, source, and container registries, narrowed by any configured Tenant allowlist. A person who can manage the space, including through the Tenant Configurator, can add hosts or select all hosts without Deployment configuration. When a Deployment Administrator sets a Tenant allowlist, the space can use only hosts that list permits. Set an allowance in GiB to limit that direction, or clear it to remove the daily check. At use time, resource ceilings cap those settings, and the Tenant's current host allowlist narrows the space's allowed hosts.

A space may choose a digest-pinned execution image approved for the Tenant and share approved External services through the Egress gateway. Docker requires permission from the Deployment operator and a Node dedicated to that Tenant.

Files persist while the Execution Pod is idle or stopped. A Node administrator may clear the default space after confirming the list of affected running Tasks. Clearing records a new wipe generation. The space remains active. Node and Tenant purge remove their spaces. Thread participants may clear their own Thread directory. Deleting a Thread also schedules its directory for removal.

If a plain HTTP proxy request already has a Host connection record when the gateway returns a proxy error, the record includes that error code. The `egress_client_closed` refusal tally counts clients that disconnect while waiting for a connection limit. Waits cancelled by gateway shutdown are excluded from that tally.

## Shell commands

Task Pods invoke Shell commands with `/bin/sh -c`. Use POSIX shell syntax, for example
`mkdir -p skills/a/references skills/b/references`. Select an installed interpreter
explicitly if your command needs its extensions.

## Network access

Commands that use the scoped Egress proxy can reach permitted public destinations through HTTP on port 80 and HTTPS on port 443. The gateway checks the Run's scope and public DNS resolution. A cached scope can take up to five seconds to reflect a host change. A remote Run also follows the Home's host ceiling. In the kind rig, the Egress bridge forwards traffic to this gateway, where the same checks apply.

The `outbound_get` capability uses its own approval and Deployment capability profile. Its `outbound_origins` list must contain each permitted canonical HTTPS origin on port 443. An empty list admits no origins. Editing the Scratch Space's hosts affects traffic through the scoped proxy and does not add origins to `outbound_get`.

## Operator configuration

The `[deployment]` settings `scratch_capacity_bytes`, `scratch_cpu_millis`, and `scratch_memory_bytes` set ceilings. `scratch_capacity_bytes` is unset by default, which is no ceiling; a Deployment Administrator may set one for the Deployment or a Tenant through `/api/capacity-limits`, which comes first (#1168). A lowered ceiling never shrinks an existing volume, and a volume the cluster cannot provision is refused with the cluster's reason. The CPU and memory defaults are 8,000 millicores and 32 GiB. `scratch_daily_sent_bytes` and `scratch_daily_received_bytes` set per-day egress ceilings, each defaulting to 1 TiB. `scratch_docker_allowed` enables Docker for the Offering, and `scratch_docker_tenants` lists additional Tenants for which Docker may be enabled. `scratch_all_hosts_allowed` defaults to `true`. Set it to `false` to disable the all-hosts setting across the Deployment while still allowing explicit host lists. Use `[deployment.scratch_tenant_hosts]` to restrict individual Tenants by name. A missing Tenant entry or a one-element `['*']` list permits all hosts. An empty Tenant list permits no hosts. `scratch_tenant_images` maps Tenant names to approved image references.

Each Task uses a dedicated Execution Pod. The Helm value `execution.pods.allowSharedTaskPods` and the deployment setting `scratch_shared_pods_allowed` default to false. Enabling the operator setting records permission to offer shared Pods. The Space settings API refuses shared Pods until Task isolation has been verified. Docker-mode Spaces always require dedicated Pods. Tasks sharing a Pod would share its memory limit and an out-of-memory event could stop more than one Task.

## HTTP API

`POST /api/threads` accepts an optional `scratch_space_id`; omission selects the Thread Node's default space. `GET` and `POST /api/scratch-spaces` list and create spaces. Creation accepts a Node, name, and optional settings; when settings are omitted the defaults are narrowed to the Tenant allowlist. `GET` and `DELETE /api/scratch-spaces/{id}` read and delete one. Settings are updated with `PUT /api/scratch-spaces/{id}/settings` using the last observed revision; stale updates return HTTP 409. Members are added with `POST /api/scratch-spaces/{id}/members` and removed with `POST /api/scratch-spaces/{id}/members/remove`; both accept a subject. `POST /api/scratch-spaces/{id}/clear` with an empty object lists affected running Tasks. Repeat it with `confirmed_tasks` set to the returned `running_tasks` to clear the space. A change to the Task list returns HTTP 409. `POST /api/threads/{id}/scratch/clear` requests a wipe of the Thread directory. `GET /api/scratch-spaces/limits?node=...` returns effective ceilings and the Tenant allowlist for the Node. Its `ceilings.all_hosts_allowed` field reports whether the Tenant can save the all-hosts setting. Each operation requires Tenant authority and applies the space's membership and Node checks.

When submitted settings violate these rules, the API returns HTTP 400 with `code: scratch_settings_invalid`, a readable `error`, and `details`. The details include `all_hosts_allowed` and a list of `violations` with a `kind` for each. Choosing `{"kind":"all"}` requires both the Deployment switch and a Tenant policy that permits all hosts. A numeric violation lists the field, the submitted value, its current bounds and whether a Deployment Administrator can raise the ceiling to admit it.
