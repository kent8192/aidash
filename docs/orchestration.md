# Kubernetes

The [v0.1.0 nonfunctional release requirements](operations/nonfunctional-release.md)
define the proposed deployment, performance, recovery and alert acceptance
boundaries. The replica defaults of the chart are not approved scale or
availability targets.

One release of the Helm chart is one Aidash Deployment, with separate server and
worker Deployments of Kubernetes. It needs its own PostgreSQL database and
deployment ID. Every replica uses the same database, identity, credentials and
Deployment Key. Pod names and replica counts never become identities.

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

Provision a namespace and an application Secret for the release. The Secret carries
`REINHARDT_SECRET_KEY` and the provider keys the installation uses. A worker does not start
without that key or `[cache_salt]`, because prompts would not be cached. PostgreSQL and NATS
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
kubectl -n aidash scale deployment aidash-aidash-server aidash-aidash-worker --replicas=0
while kubectl -n aidash get pods -o name \
  -l "app.kubernetes.io/instance=aidash,app.kubernetes.io/component in (server,worker)" | grep -q .; do
  sleep 2
done
```

Install the revision, including its migration Job.

```sh
helm upgrade --install aidash deploy/helm/aidash --namespace aidash \
  --set deployment.id=aidash://example --set existingSecret=aidash-secrets --set workloadCertificates.rootKeySecret=aidash-root \
  --set image.repository=your-registry/aidash --set image.tag=0.1.0 \
  --set frontend.image.repository=your-registry/aidash-frontend \
  --set frontend.image.tag=0.1.0 --wait
```

For access from outside the cluster, configure a reachable TLS endpoint in
`deployment.endpoint` and your ingress/load balancer. An external endpoint must stay
stable across Pod replacements. The `<release>-aidash`
Service fronts the dashboard and keeps the configured `service.type`; it is
cluster-local by default. The backend uses a separate cluster-local
`<release>-backend` Service for API traffic. Probes on port 8081 are not
exposed through either Service.

## State and dependencies

Aidash Pods run with a read-only root filesystem and zero PersistentVolumeClaims.
`memoryRecovery.backend` (`gcs` or `s3`) and `memoryRecovery.bucket` name the place of
the Workspace Memory ledger, which no process reads or writes yet
([#2848](https://github.com/kent8192/aidash/issues/2848)). PostgreSQL
retains threads, task and run IDs, journals, artifacts, leases, transaction
decisions, policy and semantic source state. Use persistent volumes or a managed
database with durable storage, tested backups, and a retention policy independent
of the Aidash Helm release. Only `aidash migrate`, run as `aidash_owner` before
the release starts, changes the schema; concurrent runs serialize.
Back up the database before an upgrade; schema rollback requires the migration's
documented preconditions, including resolving pending atomic transactions.

Aidash migrations require PostgreSQL 17 with `pg_trgm` and `vector` (`pgvector`)
installed in each Aidash database before a non-superuser application role runs
migrations:

```sql
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
CREATE EXTENSION IF NOT EXISTS vector;
```

Migrations run as `aidash_owner`, which owns the application tables. The `aidash_server` and
`aidash_worker` logins inherit DML through the `aidash_dml` group. The gateway
and Runner logins receive grants only for their own queries and schemas. External PostgreSQL
and Cloud SQL operators can use the role DDL in `deploy/postgres/workload-roles.sql` and the
post-migration grants in `deploy/postgres/gateway-grants.sql`. Self-hosted certificate deployments
also use the HBA and DN mappings in `deploy/postgres/start.py`. Runtime pool checkouts verify
the active authentication mode (`workload_certificate`, `cloud_sql_iam`, or `local`) on every
new physical connection.

The bundled PostgreSQL image defaults to 96 worker processes, and an explicit PostgreSQL
`max_worker_processes` argument can increase this for larger test topologies.

NATS must enable JetStream. Its connection URL
uses the Cell Service DNS name and the `tls` scheme. A broker outage leaves a durable PostgreSQL outbox, and
readiness depends on PostgreSQL so agents can continue durable work during that
outage. The broker validates the chain and maps the DNS SAN to the Workload user. Size PostgreSQL connection capacity for all server and worker replicas and
their isolated recovery pools, and do not assume a fixed total connection budget.

Built-in Memory and semantic vectors store embeddings and trigram indexes in PostgreSQL
using `vector` and `pg_trgm`, both supported natively on Cloud SQL for PostgreSQL 17 and
local PostgreSQL 17 (`deploy/postgres/Dockerfile`).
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
Because server and worker Deployments mount no shared ReadWriteOnce claims,
rolling updates allow one surge Pod and keep existing ready replicas until
replacements become available, and worker Pods scale horizontally across Cluster
Nodes without co-location constraints. A stopping server, frontend, preview or
egress Pod keeps accepting connections for five more seconds, until its Service
has stopped choosing it. A cloud load balancer that picks Pods or Cluster Nodes
by its own health check can need longer.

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
zero to stop the Deployment; scale them back up to resume. Removing the chart leaves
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

Read the state of a release with `kubectl` and Helm: `helm status <release>`,
`kubectl get deployments,pods,scaledobjects` and
`kubectl get events --sort-by=.lastTimestamp` in its namespace. The probe port
8081 answers `/live` and `/ready`. The dashboard shows Tasks and Runs, not
Pods.

The chart gives the server's ServiceAccount `list` access to Deployments,
StatefulSets, Pods and Events of the namespace. It cannot read Secrets or change
workloads. Do not share the namespace between teams that do not trust each other,
since Kubernetes cannot restrict `list` by label. Set `observability.enabled=false`
to remove that Role and its RoleBinding.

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

`bash scripts/test-cluster.sh kubernetes` runs the golden path on real Pods. It
checks the pinned tools by checksum, creates a kind cluster with its own
kubeconfig, installs KEDA, builds and loads the images, runs the test and removes
the cluster. It needs Docker, Python with PyYAML, curl, the Node dependencies of
`web/` and an installed Playwright Chromium. CI does not run it.

To use a cluster that already has KEDA and the images, run:

```sh
python3 scripts/cluster_acceptance.py --kubeconfig /path/to/private.kubeconfig \
  --image aidash:cluster-acceptance
```

The script creates a namespace and installs one release of the chart with its own
PostgreSQL and NATS. It then checks these steps in order:

1. The migration Job completes, and KEDA keeps the Worker Deployment at zero.
2. A person signs in through the OIDC issuer and starts a Task in Chromium. KEDA
   starts a Worker for it.
3. One of three equal participants gets the Work Claim and publishes the report.
   Its Worker process is then killed with SIGKILL and its Pod deleted, while the
   server grows to two replicas.
4. Another Pod continues the same Run with a higher `execution_generation`. The
   Task has one report, one Work Claim, one submission and one accepted judgment.
5. Both Deployments restart, KEDA removes the last Worker and the migration Job
   runs again. The Task, the report and the delivered answer stay the same, and the
   person stays signed in.
6. The dashboard shows its sign-in page and refuses the Worker demand to a browser.

Three parts are not the real ones. The model is scripted
(`scripts/cluster_fixture.py`), the OIDC issuer is `scripts/oidc_fixture.py`, and
one volume stands in for Object Storage. Aidash accepts only an HTTPS issuer or a
loopback HTTP one, so each server Pod gets a loopback relay to the issuer Pod.

Evidence goes to `private/platform/<namespace>/`: `report.json`, the Pods, events
and logs. `--keep` keeps the namespace until Ctrl+C.

References: [Pod termination](https://kubernetes.io/docs/concepts/workloads/pods/pod-lifecycle/#pod-termination),
[probes](https://kubernetes.io/docs/concepts/workloads/pods/probes/),
[Deployment updates](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/),
[kind configuration](https://kind.sigs.k8s.io/docs/user/quick-start/).
