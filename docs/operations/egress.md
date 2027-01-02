# Operate the Egress gateway

The gateway checks the Workspace Connection, attaches credentials, meters
traffic, and cuts off revoked access. Use the same checks for Scripts,
commands, browsers, MCP tools, and model calls. Keep credentials out of
Runner environments, arguments, logs, and tool results.

## Check a Connection

1. Verify the Workspace ID. The Owner configures accounts, destinations,
   and operations. A Shared Workspace cannot use a Member's personal
   ChatGPT plan. On expiry, stop and restore the intended Connection.
2. Check the destination and operation against the Connection. Deny
   out-of-scope calls even if a person consents. Hosts that a process
   reaches without a Connection follow the Workspace's network policy
   (see below).
3. For a known read, verify the actual tool schema and check that the call
   discloses no new private data. An MCP `readOnlyHint` alone is insufficient.
   For external changes, new disclosures, or uncertain effects, require
   consent from the Requester or Owner. Bind the Connection, operation,
   target, and argument digest. Route such calls through a tool that can
   check those values. An opaque tunnel cannot enforce this rule.
4. Recheck access and consent when the Run resumes and before dispatch.
   A changed target or changed arguments invalidate consent. For a Duty,
   check the Owner's advance consent against its Connection, destination,
   operation, target, and expiration. Apply ordinary consent outside it.
5. Revoke the Connection during a test transfer. Confirm that open
   responses and tunnels close and that usage settles once. Repeat
   after a Worker takes over the Run. The old generation must lose access.

## Choose which public hosts a Workspace reaches

Commands and Python in an Execution Pod, Live previews and External Agents
connect through the gateway with a credential of their Run. The Workspace's
`network` says where to. A Tenant Owner or Administrator sets it in Settings,
through the Tenant Configurator or with `PATCH /api/workspaces/{id}`:

| `network`                                          | Reached           |
| -------------------------------------------------- | ----------------- |
| `{"allow_all": true, "hosts": []}` (default)       | Every public host |
| `{"allow_all": false, "hosts": ["*.example.com"]}` | The listed hosts  |
| `{"allow_all": false, "hosts": []}`                | No host           |

The gateway reads the policy again every few seconds, so a change also ends
open connections to hosts that are no longer allowed. It refuses private,
loopback, link-local and metadata addresses under every policy. Goal judges
and Script tools get no tunnel at all; a Script reaches its declared services.

An External Agent on a personal subscription always reaches its own vendor's
sign-in and model hosts (`Harness::vendor_hosts` in `aidash-domain`), because
it cannot work without them. The ACP harness process receives a dedicated
`aidash-harness-v1` credential (Workspace `allowed_hosts` plus `vendor_hosts`),
while sandbox commands receive `aidash-run-v1` (Workspace `allowed_hosts` only)
so user commands cannot open vendor tunnels. Sign-in jobs and Goal judges use
the operator's vendor proxy, and so do all jobs of a Deployment without a
gateway.

To keep a Deployment from allowing every host, set
`execution.egress.allowAllHosts` to `false` in the chart, or
`AIDASH_EGRESS_ALLOW_ALL=false` on the gateway. A Workspace that allows all
hosts then reaches the official package sources and the hosts it lists.

## Package downloads, inspection mode, and Tenant cache

The Egress gateway never intercepts TLS (ADR 0054). Instead, Execution Pods
configure package managers (`npm`, `pip`, `uv` proxy-index, and `apt` with gzip
index ordering) to fetch public packages over plain HTTP through the gateway's
explicit origin route:

```text
http://<origin>.packages.aidash.internal/<path> -> https://<origin>/<path>
```

`<origin>` must be a valid public DNS name (IP literals and `*.aidash.internal`
are rejected), and up to 5 redirects are followed only across hosts permitted by
the requesting Workspace and dependency policy. PyPI `/simple/` index responses
(up to 32 MiB) have `https://files.pythonhosted.org/` links rewritten to
`http://files.pythonhosted.org.packages.aidash.internal/` so package files stay
on the package route without leaking `.aidash.internal` into `uv.lock` or
`package-lock.json`.

- **Default mode** (`inspect_before_install = false`): `CONNECT` tunnels remain
  available for permitted hosts. Visible package downloads stream directly while
  staging in object storage; artifacts verified against their origin registry's
  HTTPS integrity digest (npm `dist.integrity`, PyPI `/pypi/{name}/{version}/json`,
  or Debian `Packages` gzip index from `deb.debian.org` / `security.debian.org`)
  are published to the Tenant's shared cache. Unverified artifacts and requests
  carrying `Authorization`, `Cookie`, `Range`, or query strings are delivered
  to the requesting Run without entering the shared cache.
- **Inspection mode** (`inspect_before_install = true`): opaque `CONNECT`
  tunnels from sandbox credentials are refused with HTTP 403
  `egress_inspection_required` (ACP harness credentials retain `CONNECT` to
  their own `vendor_hosts`), and `git` is configured to rewrite
  `https://github.com/` onto `http://github.com.packages.aidash.internal/`.
  Plain HTTP and package-route responses are staged completely and inspected
  before byte 0 is delivered. Missing or failing inspectors fail closed with
  HTTP 503 `package_inspection_unavailable`; downloads blocked by dependency
  policy return HTTP 403 `package_refused`; inspections still running past the
  600 s wait return HTTP 503 `package_inspection_pending` with `Retry-After: 30`;
  artifacts above 2 GiB return HTTP 413 `package_too_large`.
- **Tenant package cache**: verified public packages are stored under
  `package-cache/{sha256(tenant)}/{entry_id}` and shared only within the same
  Tenant after re-checking the requesting Workspace's current host and policy
  permissions (including all redirect hosts). Every cache hit verifies the full
  object's SHA-256 before writing byte 0 (deleting and refetching upstream on
  mismatch) and meters received bytes normally. Configure per-Tenant capacity
  and idle expiry on `server` and `worker` via
  `execution.egress.packageCache.bytesPerTenant`
  (`AIDASH_PACKAGE_CACHE_BYTES_PER_TENANT`, default `10737418240` / 10 GiB;
  `0` disables caching) and `execution.egress.packageCache.idleDays`
  (`AIDASH_PACKAGE_CACHE_IDLE_DAYS`, default `30`). Workers sweep idle entries
  and orphaned staged objects hourly, and deleting a Tenant removes its
  `package-cache/{sha256(tenant)}/` prefix.

Standalone `egress-gateway` replicas run under the least-privilege
`aidash_egress` PostgreSQL role and resolve credentials, budgets, connection
records, external service admissions, and package cache metadata through the
signed internal server route `POST /internal/egress/v1/` on `AIDASH_ENDPOINT`.

## Reconcile an unknown outcome

Before dispatch, reserve one External Operation for the initiating request
or Duty event, Workspace, Task, Connection, operation, and target. Bind the
exact arguments, consent, and dispatching Run's execution generation.
Only the holder of the dispatch right can send. Resolve conflicting
arguments before dispatch. A deliberate repeat needs a new request.

If a mutating call loses its reply, keep `DispatchedOutcomeUnknown` and
leave its charge unsettled. A Work Claim expiring or a new Worker taking
over cannot authorize another send.

1. Read the original operation and its receipts. If permitted, query the
   service for the outcome.
2. If the effect occurred, settle the original attempt once. Accept late
   receipts even after the initiating Run ends.
3. Retry only with evidence that the request was never sent. Recheck
   current authority, consent, and applicable generations first.
4. If the outcome remains unknown, ask the Requester or Owner for a
   verifiable receipt or a decision to stop dependent work. Bind the
   response to the operation ID. A report of non-delivery, timeout, or
   empty search result leaves the outcome unknown. Other work can continue.

See [ADR 0286](../adr/0286-work-claims-have-bounded-ownership.md) and
[ADR 0289](../adr/0289-connections-and-plugins-use-workspace-access.md).

## Pressure and metrics

Every second a replica samples file descriptors and RSS. Each resource enters
shortage above 80% of its budget and leaves below 70%. With open-file pressure
alone, a Workspace above the mean number of open connections per active Workspace
waits until its share is available or the shortage clears. Under memory
pressure, an over-share connection receives HTTP 503 with `egress_fair_share`.
The gateway counts these refusals by scope. It also releases over-share
waiters if memory pressure begins during their wait.

The Run's Egress waits show admitted Host connections from
`egress_scope_connections.wait_ms`. External service records include their
wait in admission time.

The gateway exports its metrics over OTLP when `OTEL_EXPORTER_OTLP_ENDPOINT` is
set (ADR 0195). With the chart's Collector, Prometheus reads them from the
Collector's export (`otelCollector.metricsScrapeNamespaces`). Each gateway
replica reports:

- `aidash_egress_open_connections_total`
- `aidash_egress_waiting_connections` and `aidash_egress_fair_share_wait_seconds`
- `aidash_egress_resource_shortage` and `aidash_egress_resource_shortage_by_type{resource}`
- `aidash_egress_process_open_files`, `aidash_egress_process_rss_bytes` and `aidash_egress_borrowed_buffer_bytes`
- `aidash_egress_accept_emfile_total`

A hard descriptor limit below 65,536 logs a startup warning. Run
`manage diagnostics egress` in the gateway container and inspect
`egress_open_files` for the soft limit, hard limit and warning. Raise the
node runtime's `LimitNOFILE`, replace the gateway Pods, and verify the new
limits. An accept that encounters `EMFILE` is counted and retried after
100 ms. Idle relays return their buffers before waiting for input.

## Check outbound addresses

For each configured Egress IP group, verify the gateway's placement,
subnet, and Pod IP range. Compare an authorized IP-echo request from the
execution environment with the configured NAT addresses. Check IP
masquerading and NAT coverage for both primary and secondary subnet ranges.
A credential broker that opens the final connection supplies its own
outbound address. Test that path separately.

See [GKE additional subnets](https://cloud.google.com/kubernetes-engine/docs/how-to/multi-subnet-cluster)
and [Cloud NAT configuration](https://registry.terraform.io/providers/hashicorp/google/latest/docs/resources/compute_router_nat).
