# Kubernetes

The [v0.1.0 nonfunctional release requirements](operations/nonfunctional-release.md)
define the proposed deployment, performance, recovery and alert acceptance
boundaries. This orchestration scenario verifies a functional fixture; its
replica defaults and four-task run are not approved scale or availability targets.

The Helm chart deploys one stable Aidash node as separate server and worker
Deployments. Install the same chart twice for two independent nodes. Each node
needs its own PostgreSQL database and node ID; every replica of that node uses
the same database, identity, API credentials and Deployment Key.
Pod names and replica counts never become node identities.

## Build and deploy

Build and publish both chart images using your registry workflow. The server and
worker use the default runtime target; the dashboard uses the separate `frontend`
target, which packages the built dashboard in an unprivileged NGINX image. The
runtime image includes the dashboard assets and runs as UID 10001 without build
tools. Both ARM64 and AMD64 builds use their native Rust target. Use immutable
image tags for each rollout; the chart does not publish images.

```sh
docker build -t your-registry/aidash:0.1.0 .
docker push your-registry/aidash:0.1.0
docker build --target frontend -t your-registry/aidash-frontend:0.1.0 .
docker push your-registry/aidash-frontend:0.1.0
```

### Build without network access to crate sources

The Rust stage downloads every crate from crates.io and from the pinned Git
sources. Where the build host reaches them slowly or not at all, fetch the crates
once on a host that does and pass them to the build as the `cargo-vendor` build
context. Cargo then builds with `--offline` and reads only that directory.

```sh
mkdir -p target
cargo vendor --locked --versioned-dirs target/cargo-vendor > target/cargo-vendor-config.toml && \
  mv target/cargo-vendor-config.toml target/cargo-vendor/config.toml
docker build --build-context cargo-vendor=target/cargo-vendor -t your-registry/aidash:0.1.0 .
```

`config.toml` is the source configuration `cargo vendor` prints. Write it
outside the directory first: `cargo vendor` empties the directory before it
copies the crates. The build replaces the directory it names with the mounted
one, so the context may be created anywhere. Vendor again whenever `Cargo.lock`
changes: an offline build fails on a crate the directory lacks. A non-empty
context without `config.toml` fails the build instead of falling back to the
network. A build without the context is unchanged. The image's toolchain and the
dashboard's npm packages still come from the network.

Provision a namespace and an application Secret for each Deployment. The Secret carries
`REINHARDT_SECRET_KEY` and the provider keys the installation uses. PostgreSQL and NATS
authenticate server, worker and migration with their individual Workload Certificates.
Provision the root and public trust as described in the [chart README](../deploy/helm/aidash/README.md).
Mount the separate Deployment Key at `deployment.key.file` when configured.

The ordinary server opens its enrolment listener first. PostgreSQL and NATS enrol
through that listener. The release's migration Job self-issues, applies native migrations
as the owner and provisions JetStream. The server checks every configured schema ledger
every five seconds and opens application traffic when they match.

On an upgrade, old servers and workers must not write while the schema changes.
Scale both roles to zero and wait for their Pods to drain before migrating; the
`helm upgrade` below restores the configured replica counts. A first install has
nothing to drain:

```sh
for node in node-a node-b; do
  kubectl -n aidash scale deployment "$node-aidash-server" "$node-aidash-worker" --replicas=0
  while kubectl -n aidash get pods -o name \
    -l "app.kubernetes.io/instance=$node,app.kubernetes.io/component in (server,worker)" | grep -q .; do
    sleep 2
  done
done
```

Install the revision, including its migration Job.

```sh
helm upgrade --install node-a deploy/helm/aidash --namespace aidash \
  --set deployment.id=aidash://node-a --set existingSecret=node-a-secrets --set workloadCertificates.rootKeySecret=node-a-root \
  --set image.repository=your-registry/aidash --set image.tag=0.1.0 \
  --set frontend.image.repository=your-registry/aidash-frontend \
  --set frontend.image.tag=0.1.0 --wait
helm upgrade --install node-b deploy/helm/aidash --namespace aidash \
  --set deployment.id=aidash://node-b --set existingSecret=node-b-secrets --set workloadCertificates.rootKeySecret=node-b-root \
  --set image.repository=your-registry/aidash --set image.tag=0.1.0 \
  --set frontend.image.repository=your-registry/aidash-frontend \
  --set frontend.image.tag=0.1.0 --wait
```

Register reciprocal Node Registrations using `http://node-a-backend.aidash.svc:8080` and
`http://node-b-backend.aidash.svc:8080`. For independent clusters, configure a
reachable TLS endpoint in `deployment.endpoint` and your ingress/load balancer. An
external endpoint must stay stable across Pod replacements. The `<release>-aidash`
Service fronts the dashboard and keeps the configured `service.type`; it is
cluster-local by default. The backend uses a separate cluster-local
`<release>-backend` Service for API and peer traffic. Probes on port 8081 are not
exposed through either Service.

## State and dependencies

Aidash Pods run with a read-only root filesystem. Built-in Memory additionally
requires an independently initialized and retained Home recovery ledger through
`memoryRecovery.existingClaim`. Server and worker share that ReadWriteOnce claim;
it must not be restored from a PostgreSQL backup. PostgreSQL
retains threads, task/run IDs, journals, artifacts, leases, transaction
decisions, policy and semantic source state. Use persistent volumes or a managed
database with durable storage, tested backups, and a retention policy independent
of the Aidash Helm release. Only `aidash migrate`, run as `aidash_owner` before
the release starts, changes the schema; concurrent runs serialize.
Back up the database before an upgrade; schema rollback requires the migration's
documented preconditions, including resolving pending atomic transactions.

Aidash migrations require PostgreSQL 17 with `pg_jsonschema` 0.3.4 installed and
the extension created in each Aidash database before the application role runs
migrations. A database server administrator must install the extension files and
run this command as a PostgreSQL superuser (the extension declares
`superuser = true`):

```sql
CREATE EXTENSION pg_jsonschema WITH SCHEMA public;
```

The migration calls `public.jsonschema_is_valid(json)` directly and fails if the
extension is unavailable; it does not substitute partial JSON shape checks.
Ensure the Aidash database roles can execute that public function. Migrations
run as `aidash_owner`, which owns the application tables. The `aidash_server` and
`aidash_worker` logins inherit DML through the `aidash_dml` group. The gateway
logins have grants for their own queries. The image provisions roles, extensions,
peer-only local administration and verified certificate login. External PostgreSQL
operators can use the role DDL in `deploy/postgres/workload-roles.sql`, the HBA
and DN mappings in `deploy/postgres/start.py` and the post-migration grants in
`deploy/postgres/gateway-grants.sql`. The server checks PostgreSQL 17's
`SYSTEM_USER` on every new pool connection.

The bundled PostgreSQL image applies `pgroonga_crash_safer` preloading and
`pgroonga.enable_crash_safe=on` on every server start, including retained data
directories. It defaults to 96 worker processes; an explicit PostgreSQL
`max_worker_processes` argument can increase this for larger test topologies.
These settings support the single-primary recovery profile described in
[native memory recovery](memory-recovery.md).

NATS must enable JetStream and persist its storage directory. Its connection URL
uses the Cell Service DNS name and the `tls` scheme. A broker outage leaves a durable PostgreSQL outbox;
readiness depends on PostgreSQL so agents can continue durable work during that
outage. The broker validates the chain and maps the DNS SAN to the Workload user. Size PostgreSQL connection capacity for all server/worker replicas and
their isolated recovery pools; do not assume a fixed total connection budget.

Semantic memory (contract (b) in [architecture](architecture.md#memory-contracts))
stores vectors and keyword indexes in PostgreSQL using pgvector and PGroonga. Provision the extensions from `deploy/postgres/Dockerfile`, persist
the PostgreSQL data directory, and select an exact embedding provider version in
the thread semantic index. PostgreSQL also holds canonical content and durable
retry/deletion records. PGroonga's crash-safe worker settings are
included in the database image; recovery and index reconciliation run after a
database outage.
The default chart connects to externally managed dependencies. The optional
[GCP Environment chart](../enterprise/infra/gcp/helm/environment/README.md) supplies retained
PostgreSQL 17, JetStream and edge workloads within the shared cluster. The acceptance
runner supplies disposable StatefulSets and PVCs for PostgreSQL and JetStream;
its fixture passwords and unprotected network are local-test settings.

## Scale, update and stop

Set `server.replicas` and `worker.replicas` through Helm/GitOps, or opt into
dynamic worker scaling with `worker.autoscaling.enabled=true` (ADR 0193). Each
worker Pod runs concurrent Work Queue execution loops up to `worker.slots`.
Allow for each replica's [disk-backed spool](../deploy/helm/aidash/README.md#worker-spool)
when sizing Cluster Nodes. The default worker requests `3Gi` of ephemeral storage.
Without a Home ledger or shared capability storage claim, rolling updates allow
one surge Pod and keep existing ready replicas until replacements become
available. With `memoryRecovery.existingClaim` or
`capabilities.storage.existingClaim` (ReadWriteOnce shared claims), required Pod
affinity co-locates both roles on one Cluster Node and `Recreate` prevents
Multi-Attach during replacement; this profile pauses during replacement and disk
reattachment, and any worker autoscaling remains bounded by that single Cluster
Node's capacity. Deployments without shared RWO claims can scale worker Pods
horizontally across Cluster Nodes.

Workers push their metrics over OTLP (ADR 0195) instead of serving
`/metrics`, including `aidash_work_queue_runnable_items` and
`aidash_work_queue_active_concurrency`. The worker HPA reads the Collector's
Prometheus export through a Prometheus Adapter (see the chart README).
With `worker.autoscaling.enabled=true`, Helm omits fixed `spec.replicas` on the
worker workload, reserves PostgreSQL connection budget capacity up to
`worker.autoscaling.maxReplicas` (default `8`), and renders an `autoscaling/v2`
`HorizontalPodAutoscaler` targeting `aidash_work_queue_runnable_items`
(`AverageValue` `worker.autoscaling.targetRunnableItemsPerPod`, default `4`,
between `minReplicas` `1` and `maxReplicas` `8`). Configure resources, node
selectors, affinity, tolerations and image pull secrets through the chart values.
Replica count zero stops that role while retaining its DB. Scale both roles to
zero to stop a node; scale them back up to resume. Removing the chart leaves
externally managed databases and volumes intact.

The runtime handles SIGINT and SIGTERM. It stops claiming new work, marks probe
readiness unavailable, drains current worker steps and HTTP requests for up to
20 seconds, then cancels remaining tasks. The chart gives it at least 25 seconds
before forced termination (30 by default). Long streams or effects may exceed
that budget; persisted leases, fencing and invocation replay rules determine
recovery. A shutdown is never treated as evidence that an external effect did
not occur. Unsafe effects pause for reconciliation; idempotent effects reuse
their durable key. SIGKILL bypasses draining and exercises the same recovery.

Port 8081 provides `/live` for process liveness and `/ready` for database readiness
and draining. A startup probe allows the migration check and initial connections to
finish before liveness checks begin. Unavailable PostgreSQL removes a Pod from service
without putting it in a liveness-driven restart loop. A background service logs a
database failure and retries it, and `aidash_background_service_failures_total`
counts each failure. When the API, probe or metrics listener fails to accept a
connection, it waits one second and tries again. A temporary file descriptor
shortage can clear between attempts. During a sustained shortage, `/live` stops
answering. The chart checks liveness every 10 seconds with a 2-second timeout and
restarts the Pod after three consecutive failures, clearing any descriptor leak.
A service that ends through a panic or a listener bind error terminates the
process so the Deployment can replace it.

## Observe

The dashboard's Deployment page shows desired, ready, updated and available
replicas, controller generation, Pod readiness/restarts, waiting/termination
reasons and current Kubernetes events. All controls are available in English and
Japanese; native Kubernetes diagnostic messages retain their original text.
An observation failure hides old successful observations and shows an error.
The page remains available while an atomic transaction blocks ordinary reads.

Atomic-manifest recovery has a separate acceptance profile: `scripts/test-cluster.sh kubernetes transactions`. It uses independent Node databases, real Pod replacement at durable cuts, worker scaling and same-version rolling replacement, retaining case traces and durable diagnostics in `private/transaction-acceptance/`. The platform, transaction and remote-memory profiles are available for manual execution outside CI. See the [transaction evidence register](operations/transaction-acceptance.md); these functional fixtures do not establish mixed-version compatibility, availability or restore targets.

The remote-memory profile, `scripts/test-cluster.sh kubernetes remote-memory`,
provisions two HTTP Nodes, separate PostgreSQL databases with pgvector/PGroonga,
and deterministic providers. Each Node approves a Workspace Retrieval source
for its research Agent. The Home Tenant Administrator selects the embedding
model before the driver creates a Thread index. The driver indexes four Thread
messages and requires Home retrieval on the remote Grant. The provider checks
the Native receipt for the shared message and, only for the exact executor,
the message scoped to its Node, Agent and version.

The profile kills the ordinary executor during inference, then generates a Home ancestor that
creates a real child Task and prepares the child Agent at B. After approval it
kills Home during a reserved embedding request, holds the outage until a durable
retry, restarts both servers/worker and PostgreSQL, and verifies lineage, receipts,
unknown charges and source-invalidation controls. Production leases expire
naturally. Only this run's namespace and cluster are removed. `remote-memory.json`,
provider requests, source/image identities and server logs are retained under
`private/transaction-acceptance/` for the manual run. These are
semantic execution recovery cases; the other section-12 acceptance gates remain
separate.

The observer has namespaced `list` access only to Deployments, StatefulSets,
Pods and Events, and returns resources for its configured Helm release.
Production's disk-holding workloads are StatefulSets (ADR 0067), so it reports
them with the Deployments. Only Deployment Administrators can
read `/api/deployment`. It cannot read Secrets or mutate workloads. Do not share
the namespace across mutually untrusted teams, since Kubernetes list RBAC
cannot restrict objects by label. Set `observability.enabled=false` to remove
that Role/RoleBinding and token mount. Observation is disabled outside a
configured Kubernetes namespace. Tokens are reread on each request for rotation.

## Shared GKE Environments and Execution Pods

GCP Environments share GKE Standard; each Environment has its own namespaces and
Ubuntu/containerd N2 pool. The [opt-in execution components](../deploy/helm/aidash/README.md)
install pinned upstream gVisor and gate the RuntimeClass on a verified Cluster
Node label. The only verified GCP execution profile uses those Ubuntu pools.
The Runner, guard and installer come from the trusted workflow ref, including
fork previews; their independent image values never inherit deployed source.
The guard and installer have host PID/path access and never `hostNetwork`.

The single Runner retains its journal on a ReadWriteOnce claim and uses
`Recreate`. It invokes the guard on the Execution Pod's original Cluster Node.
Guest `processes=128` is independent of Sentry `host_tasks=512`, and resource
evidence records both. A lost or drained Cluster Node leaves in-flight operations
uncertain through existing recovery; no Kubernetes deletion, eviction or drain
acknowledgement becomes a new termination proof, and accepted code is not replayed.

The gated idle seal closes edge admission and gracefully drains both server and
worker. It keeps the Runner, edge, database and observer available for a fresh
post-drain observation. Active or unavailable sources require restoring both
roles and admission; only an idle verdict permits stopping the Runner and the
remaining workloads. Work that starts between the last idle observation and
the drain can be interrupted **even without `force`**. The activity CronJob
persists minute observations; missing or stale observations block automatic stop.
Stopping retains PVCs. Destroy is the separate deletion action. The GCP lifecycle
controller drives this sequence through `kubectl` and Helm; see the
[GCP Environments guide](../enterprise/infra/gcp/README.md). Real GKE Cluster Node loss,
Spot preemption and disk reattachment drills remain open; see the
[Phase 4 handoff](../enterprise/docs/operations/issue-155-phase4.md).

## Acceptance

For a complete disposable run, use `bash scripts/test-cluster.sh kubernetes`. This command verifies pinned tool checksums,
creates a private kubeconfig, builds/imports the image, runs browser checks and removes
the cluster. These manual acceptance runs need Docker, Python, curl,
Node dependencies and an installed Playwright Chromium.

To use a cluster you have already created, build and import the image, then run:

```sh
python3 scripts/cluster_acceptance.py --kubeconfig /path/to/private.kubeconfig \
  --distribution kubernetes --image aidash:orchestration-local
```

The runner requires an explicit kubeconfig and creates a unique namespace. It
provisions two Deployments and executes the research golden path on the default
Node of a Tenant on Deployment A using a local OpenAI-compatible model fixture.
A Tenant subject registers and approves the model, HTTP Tool and two Agents,
discovers the researcher, opens a Thread on that Node and claims its root Task
for the coordinator. The coordinator delegates to the researcher's discovered
Node address. The Tenant subject answers Tool call approvals.
The disposable fixtures provision core execution storage and a Provider Credential
Store with temporary keys so the Agents' default bindings can be admitted.
The runner kills Node A's worker after an effect, scales server/worker replicas, rolls
every Deployment, stops and resumes workers, and checks stable identities,
original task/run/artifact IDs and three unique external effects. It checks the
real Kubernetes observation API and writes evidence under `private/platform/`.
The Python runner only deletes the namespace it created. `--keep` retains it until Ctrl+C
for browser inspection. The all-six integrated release scenario is separate.
Scoped remote execution across Nodes is covered by `scripts/test-acceptance.sh`;
the platform journey does not use the removed implicit peer delegation protocol.

The `transactions` and `remote-memory` profiles write Node
Registrations and Peer Mappings, which only a Tenant Administrator acting through
a browser Mapping may do. Their runners start the test OIDC issuer from
`scripts/oidc_fixture.py` as a Pod in the namespace. Each server Pod gets a
loopback relay sidecar, because Aidash accepts only an HTTPS issuer or a
loopback HTTP one. The runner port-forwards the same loopback port on the host,
logs in through it, and has the Deployment Administrator approve the Mapping.
The issuer image is `python:3.13-slim`, pulled into the cluster.

References: [Pod termination](https://kubernetes.io/docs/concepts/workloads/pods/pod-lifecycle/#pod-termination),
[probes](https://kubernetes.io/docs/concepts/workloads/pods/probes/),
[Deployment updates](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/),
[kind configuration](https://kind.sigs.k8s.io/docs/user/quick-start/).
