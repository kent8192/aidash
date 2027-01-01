# Aidash chart

The default chart starts the application, PostgreSQL, NATS with JetStream and a migration Job.
Provision the application Secret (`existingSecret`, default `aidash-workspace`).
Set `deployment.id` to a stable `aidash://<name>` or keep the ID derived from the
release namespace and name. All workloads in the release use the same ID.

Start a fresh release with its own storage. The bundled PostgreSQL StatefulSet
uses a new `workspace-data` claim and the `aidash_workspace` database. For an
external PostgreSQL service, point `workloadCertificates.databaseName` at a
new database. Leave previous installations and their volumes intact.
Set `frontend.enabled: false` when the application image serves the web bundle.

## Workload Certificates

Create a ConfigMap named `<release>-workload-trust` with the public P-256 CA PEM in
`ca.pem`. Supply a Secret named by `workloadCertificates.rootKeySecret` with the
private key in `root.key`, or set `workloadCertificates.kmsVersion` to the immutable
P-256 Cloud KMS version. Grant signing access only to the server and migration identities.
Each Deployment needs its own root. Set `workloadCertificates.cell` to its permanent
Cell name. The default is `default`. The chart sets the passwordless connection URLs.
Enrolment uses 600-second projected ServiceAccount tokens and the server's TokenReview RBAC.

For existing services set `workloadCertificates.postgresService` and
`workloadCertificates.natsService` to DNS names in their server certificates.
Configure client certificate login and renewal on those services. PostgreSQL uses
`hostssl ... cert clientname=DN` and the exact DN map from `deploy/postgres/start.py`.
NATS uses `verify_and_map` and the allowlist from `deploy/nats/start.py` for the
Deployment ID, activation namespace and Cell. Both trust the Deployment's public root.
Allow the server, Workers and Egress Gateways to reach NATS on TCP 4222.
Core NATS carries transient identifiers for Run news, work, demand and
enforcement. Keep the server, Workers, Gateways and broker on the same
`activation.namespace` and `workloadCertificates.cell`. Workers join the
`workers` queue group while they have free Slots. Existing JetStream
permissions remain available during the transition.

Only deployment-wide server and migration can hold additional `core.databases.cell_<name>`
bindings. Each Cell-bound process receives its own database as `core.databases.default`.

See [orchestration](../../../docs/orchestration.md) for the startup order and
[ADR 0200](../../../docs/adr/0200-workload-certificates.md) for root replacement.

`image.digest` (`sha256:<hex>`) pins server and worker to
`<repository>@<digest>` and takes precedence over `image.tag`. `release.sourceSha`
(40 hex characters) annotates both Deployments with `aidash.run/source-sha`, so a
controller can tie a completed rollout to the deployed commit.

For Cloud common authentication, `commonAuth.existingSecret` names an existing
Secret with `settings.toml`, `ca.pem`, `cloud.pem` and `cloud-key.pem`. Both server
and worker mount it read-only, using a managed profile over the image's base
settings; simultaneous `gcip.settings` is refused. See the
[configuration and certificate procedure](../../../enterprise/deploy/standalone-service/cloud-common-auth.md).
Auth and Marketplace have their own releases and do not join this chart.

Server and worker have separate Kubernetes ServiceAccounts. Set
`server.serviceAccount.annotations` and `worker.serviceAccount.annotations` to
their respective `iam.gke.io/gcp-service-account` annotations. These annotations
grant no IAM permissions by themselves. Environment pool selection and taints go
in `environment.nodeSelector` and `environment.tolerations`; no Pod uses
`hostNetwork`. The default loss tolerations are 30 seconds. Disk detach/reattach
still determines recovery time.

Server, worker and Runner run as stateless Deployments using `RollingUpdate`
with no persistent volume claims (ADR 0276, ADR 0278). Worker Pods scale
horizontally across Cluster Nodes with KEDA without Pod
co-location affinity. Configure `capabilities.storage` (`type: gcs` or `s3` with
`bucket`) for Workspace-owned blobs and upload staging, and `memoryRecovery`
(`backend: gcs` or `s3` with `bucket`) for the Workspace Memory ledger, which no
process reads or writes yet ([#2848](https://github.com/kent8192/aidash/issues/2848)).
NATS JetStream runs in `Memory` mode without a persistent volume claim, and
database authentication selects `workload_certificate`, `cloud_sql_iam`, or
`local` through `database.authMode` (ADR 0277).

## Telemetry (OpenTelemetry)

Server, Worker and Egress gateway processes export traces, logs and metrics
over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set. Stderr text logs
remain available. Worker scaling works with telemetry disabled.

Every workload gets `OTEL_SERVICE_NAME` (`aidash-server`, `aidash-worker`,
`aidash-egress`) and `OTEL_RESOURCE_ATTRIBUTES`
(`k8s.namespace.name`, `k8s.pod.name`, `service.instance.id`, from the Downward
API). Choose one destination:

- `telemetry.otlpEndpoint`: an external OTLP/HTTP endpoint (no in-chart Collector).
- `otelCollector.enabled: true`: an in-chart OpenTelemetry Collector
  (`otel/opentelemetry-collector-contrib`, pinned by tag and digest) receiving OTLP
  on 4317 (grpc) and 4318 (http), with `memory_limiter`, `resourcedetection` and
  `batch` processors and one pipeline each for traces, logs and metrics. The
  workloads' endpoint is set to its Service. Exporters, each optional:
  `otelCollector.exporters.otlphttp` (any OTLP/HTTP backend),
  `googlecloud` (Cloud Trace, Cloud Logging and Cloud Monitoring through
  Workload Identity on `otelCollector.serviceAccount.annotations`) and
  `prometheus` (metrics only, on `otelCollector.prometheusPort`, default `8889`).
  A pipeline with no exporter falls back to the `debug` exporter. `k8sattributes`
  is not used: the Downward API attributes avoid Kubernetes API RBAC.

`telemetry.traceSampleRatio` (`OTEL_TRACES_SAMPLER_ARG`, ParentBased, default `1.0`)
and `telemetry.metricExportIntervalMs` (`OTEL_METRIC_EXPORT_INTERVAL`, default
`60000`) tune the application.

### Alerts and series labels

`executionAlerts.enabled` renders a `PrometheusRule` (needs the
`monitoring.coreos.com` CRD) and Prometheus must scrape the Collector's exporter
(its Pod carries `prometheus.io/scrape` and `prometheus.io/port`; add Prometheus's
namespace to `otelCollector.metricsScrapeNamespaces` for the NetworkPolicy). The
exporter copies resource attributes to labels, so `job` and `instance` now name
the Collector. Series carry `k8s_namespace_name`, `k8s_pod_name`, `service_name`
and `service_instance_id`; the alert guards join on
`k8s_namespace_name, k8s_pod_name` instead of `instance, job`.

## Archive spool

Server and worker Pods read a Task Layer archive by spooling it whole
([ADR 0255](../../../docs/adr/0255-keep-blob-io-outside-transactions-and-materialize-checkpoint-trees-asynchronously.md)
section 4): the worker while it builds a Checkpoint Tree, the server while it
inspects a live volume. Each Pod gets a private `emptyDir` at
`/var/lib/aidash/archive-spool`, separate from the `64Mi` `/tmp`.

`server.archiveSpool.sizeLimit` and `worker.archiveSpool.sizeLimit` (default
`2Gi`, a whole number of `Mi`, `Gi` or `Ti`) size the volume and, through
`AIDASH_ARCHIVE_SPOOL_BYTES`, the bytes one process may spool at once. An
archive larger than the limit is refused, so set it above the largest
checkpoint a Task may save. A larger value also lets archives spool side by
side. Raise `resources.*.ephemeral-storage` with it: rendering fails unless the
limit covers this spool, the worker spool below, `/tmp`, and some room for the
logs and the writable layer. A process that cannot create a file there fails to
start.

## Worker spool

Each worker Pod gets a private, disk-backed `emptyDir` at
`worker.spool.path` (default `/var/lib/aidash/spool`). The root filesystem
stays read-only and `/tmp` keeps its separate `64Mi` volume. Use the spool for
in-flight media and Closing Extraction under [ADR 0246](../../../docs/adr/0246-worker-inference-streams-media-under-a-process-wide-memory-budget.md).
Files can survive a container restart within the same Pod. The worker must
clean up abandoned files. Pod replacement discards the volume.

The chart sets `AIDASH_WORKER_SPOOL_DIR` to the mount path and
`AIDASH_WORKER_SPOOL_MAX_BYTES` to the process budget in decimal bytes.
`worker.spool.sizeLimit` accepts a positive whole number of `Ki`, `Mi`, `Gi` or
`Ti`. It defaults to `2Gi` (2147483648 bytes). Set `worker.spool.maxBytes` to
reserve part of the volume for filesystem overhead. Leaving it unset gives
the worker the full volume budget. Choose an absolute path that does not
overlap another mount. Use `worker.spool.enabled: false` only with images that
can run without the spool. This omits the volume, mount and both variables.

Both `worker.resources.requests.ephemeral-storage` and
`worker.resources.limits.ephemeral-storage` default to `5Gi` per Pod. That
leaves `960Mi` for logs and the container writable layer after both spools and
`/tmp` fill. When resizing, keep the limit above the sum of the three volumes and
request enough storage for the expected peak. Before rollout, check Node
capacity for all replicas and any rolling update surge. Treat these defaults
as starting values and tune them from observed spool, log, RSS and cgroup usage.

## Worker autoscaling

By default, Helm runs one Worker. To scale to zero, install KEDA with its
`ScaledObject` CRD and enable `worker.autoscaling`. Keep at least one server
replica running. The example below uses the chart defaults for capacity and timing.

```yaml
worker:
  slotsPerPod: 64
  autoscaling:
    enabled: true
    grpcPort: 8082
    minReplicaCount: 0
    maxReplicaCount: 16
    pollingInterval: 15
    cooldownPeriod: 300
```

The [KEDA External Push Scaler](https://keda.sh/docs/2.21/concepts/external-scalers/)
uses an `external-push` trigger with `scalerAddress` set to
`<release>-backend.<namespace>.svc:8082`. The chart sets
`AIDASH_SCALING_GRPC_LISTEN=0.0.0.0:8082` on the server when scaling is enabled.
Change `worker.autoscaling.grpcPort` to move the listener and Service together.
`worker.slotsPerPod` sets both `targetSlotsPerWorker` and `AIDASH_WORKER_SLOTS`.

The always-on server checks PostgreSQL for demand and upcoming deadlines even
at zero Workers. Core NATS signals prompt a recheck. Periodic checks cover lost
signals and KEDA continues polling if the push stream disconnects. Polling and
cooldown values are in seconds. After three failed metric reads,
`currentReplicasIfHigher` protects running capacity with a fallback of one
replica. Alert operators when demand cannot be read.

The defaults reach 16 Pods of 64 Slots, 1,024 Slots in all
([ADR 0287](../../../docs/adr/0287-scale-execution-capacity-independently-of-participation.md)).
The chart gives the server that product as `AIDASH_WORKER_MAX_SLOTS`, the most
`demand_slots` it reports. With autoscaling off, `worker.replicas` takes the
place of `maxReplicaCount`.

KEDA owns the Worker replica count. Helm omits `spec.replicas` and sizes the
database pools for `maxReplicaCount`. Disable autoscaling to use
`worker.replicas` again. Egress gateway scaling is independent.

`AIDASH_DATABASE_CONNECTION_BUDGET` is the number of connections that one server
or Worker process may open, not a number of Slots. With the default 8Gi
PostgreSQL it is 29 for 16 Workers and 51 for eight. Raise
`database.postgresMemoryLimit` along with `maxReplicaCount` if steps wait for a
connection. The chart refuses less than 12 per process.

The backend NetworkPolicy restricts the gRPC port to the KEDA operator.
It also keeps `GET /api/scaling/worker-demand` available on port 8080. Set
`worker.autoscaling.operatorNamespace` and `operatorName` to match the
operator's namespace and `app.kubernetes.io/name` label. They default to
`keda` and `keda-operator`. Keep the demand endpoint internal. The bundled
frontend blocks `/api/scaling/`. Apply the same restriction at any other edge.

On scale-in, the Worker preStop hook signals the enrolment supervisor.
The supervisor forwards SIGTERM once and waits for the Worker to stop
acquiring steps and finish or checkpoint active work. The default
`terminationGracePeriodSeconds` of 30 covers the 20-second application drain.

## Edge, settings and network

`keylessEndpoints.permittedPrivateOrigins` sets `AIDASH_KEYLESS_PRIVATE_ORIGINS` on
the server and workers. A Workspace's model or embedding definition without
`provider_credential` calls its endpoint without a key, and it may connect only
to public addresses unless its exact origin, such as `http://ollama.lan:11434`,
is listed here. Workspace HTTP and MCP tool endpoints and Agent Plugin remote MCP
servers follow the same rule and share this list. Every resolved address is
checked when the connection is made, and a default port is omitted from an
origin.

`trustedProxy.cidrs` sets the server's `AIDASH_AUTH_TRUSTED_PROXY_IPS`: socket
peers, given as exact IPs or CIDR networks such as the cluster Pod range, that may
supply a single `X-Real-IP`. Pair it with `backendIngress.podSelectors`, which
adds same-namespace Pod selectors such as `{aidash.run/edge: env}` to the
backend NetworkPolicy. This release's frontend, Egress gateway, external
agent jobs and KEDA operator also get access when enabled.

The default `providerCredentials.settings: postgres` uses the encrypted PostgreSQL
Store. Provision independent `AIDASH_PROVIDER_STORE_MASTER_KEY` and
`AIDASH_PROVIDER_FINGERPRINT_KEY` entries in the Secret named by
`existingSecret`, or in both role-specific Secrets. The chart requires a Secret
reference for each role. Self-hosted subjects can then connect a ChatGPT plan.

As an override, `providerCredentials.settings` takes the managed Provider Credential descriptor
`{fingerprint_key, store, broker, tenant_secret_broker}`, never key material. The
chart validates it (a Secret Manager Store with its BYOK project and Environment,
the fingerprint key referenced as `AIDASH_PROVIDER_FINGERPRINT_KEY`, and any
broker whose audience is that Environment), renders
`{"provider_credentials": ...}` into a ConfigMap and points
`AIDASH_PROVIDER_CREDENTIAL_SETTINGS` at it. Each broker comes with the
`service_account` it runs as: the server answers a broker's question about a Run
only for an ID token that Google signed for that account and for
`deployment.endpoint`, which must therefore be the public HTTPS address.
`tenant_secret_broker` names the server-side broker (endpoint, issuer, audience
and the server signing key's version); its `audience` must be `<Environment>-tsec`, distinct from the
provider token audience. It is required for a Secret Manager Store when a broker
is configured or `execution.egress.enabled` is set. Pass the all-null descriptor
to override file settings with "no managed Store"; `null` renders nothing.
`gcip.settings` takes `{dashboard: {gcip: {...}}}` with only the managed public
GCIP keys; its `public_origin` must equal `deployment.endpoint`. It is rendered the same
way for `AIDASH_GCIP_SETTINGS`. Changing either restarts server and worker.

## Deployment Offering and initial KMS key

`deployment.settings` is an optional public startup descriptor. It accepts only
`offering` (`self-hosted`, `cloud`, or `dedicated`) and an optional `key` object
containing only `kms`, a full numeric CryptoKeyVersion reference. Unknown fields,
file paths, null keys and KMS keys for `self-hosted` are refused. Its default
`null` preserves the image/profile defaults: Community is Self-hosted and the
Enterprise image is Cloud. The binary still refuses an incompatible Offering
before connecting to its database.

A separately identified Dedicated Deployment uses the Enterprise image, its own
release, namespace, database and stable Deployment id. For example:

```yaml
image:
  repository: REGISTRY/aidash-enterprise
  digest: sha256:REVIEWED_IMAGE_DIGEST
existingSecret: dedicated-runtime
deployment:
  id: aidash://dedicated-example
  endpoint: https://dedicated.example.com
  settings:
    offering: dedicated
    key:
      kms: projects/PROJECT/locations/LOCATION/keyRings/RING/cryptoKeys/KEY/cryptoKeyVersions/1
```

Provision the image, runtime Secret, signing key and service-account
IAM separately. Omit `key` when signing is disabled. These are
public references, never private key material; they grant no signing permission.
The chart wraps the descriptor in `{"deployment": ...}` in a read-only ConfigMap
and sets `AIDASH_DEPLOYMENT_SETTINGS` for both server and worker. It participates
in the Pod settings checksum. The shared loader merges it over base/profile TOML;
fields it omits retain their profile values. Management commands run inside those
containers inherit the same source. A Job copied from the server template must
retain its environment, volumes and mounts; the managed GCP migration does so.

One Deployment identity keeps one Offering. A connected Helm install/upgrade
checks the installed descriptor and refuses its removal, an Offering change,
or replacement/removal of an existing initial KMS reference. Adding a first key
is allowed. Offline `helm template` cannot inspect installed state; declarative
controllers must preserve these invariants when applying rendered manifests.
Do not reinterpret a retained Deployment/database by editing its Offering.

Settings are read at process startup, so an accepted descriptor addition changes
the checksum and restarts both roles. Retain the initial KMS reference across
restarts and use `manage deployment-key rollover --expected-current <key-id>
--kms <successor-version>` for subsequent keys. The persisted predecessor-proven
schedule stays authoritative after restart, even after its initial signer retires;
changing chart settings is not a rollover. Run the management command with the
same settings, database access and workload identity as the Deployment.

## Metadata server egress

On GKE every node pool runs `GKE_METADATA`, so a Pod that reaches the metadata
server (`169.254.169.254`) receives only its own Kubernetes ServiceAccount's
identity and never the node's credentials. The chart still closes that path for
Pods that have no use for it, so a compromised Pod holds no federated token
either. `metadataServerEgress.enabled` (default `true`) renders the NetworkPolicy
`<release>-aidash-metadata-egress`, which selects every Pod of the release
namespace that does **not** carry the label `aidash.run/metadata-server` and
admits all egress except `169.254.169.254/32` and `169.254.169.252/32`. Server and worker carry the label;
nothing else does, so a new workload is blocked until someone labels it on
purpose. With `execution.guard` or `execution.installer` enabled, the same policy
is rendered in their namespaces (`<release>-aidash-guard-metadata-egress`,
`<release>-aidash-installer-metadata-egress`). The companion
[environment chart](../../../enterprise/infra/gcp/helm/environment/README.md) renders its own
policy for its Pods.

Upgrading a running release from a chart version without the label needs care.
Helm applies the NetworkPolicy before the Deployments, and the server and worker
Pods already running lack the label until their replacements roll out, so they
lose the metadata server (and with it Workload Identity token refresh) for the
length of that rollout. The GCP controller is unaffected: every upgrade it runs
(`deploy` and `reload` in `enterprise/infra/gcp/control/kube.py`) renders server and worker
at zero replicas and starts labelled replacements afterwards. A direct
`helm upgrade` of a release with live writers must either scale server and worker
to zero first, or upgrade once with `metadataServerEgress.enabled=false` and
enable it in a second upgrade after the labelled Pods are Ready.

NetworkPolicy egress is additive across policies, so no other policy that selects
these Pods may grant egress. The chart's other policies are ingress-only, and
`scripts/test_helm_execution.py` fails if one gains an egress rule. The policy
covers IPv4 only, which is the verified GKE profile; it does not admit IPv6, so
dual-stack clusters need a reviewed variant. No Aidash Pod uses `hostNetwork`: a
host-network Pod bypasses NetworkPolicy and reaches the metadata server as the
node. Every workload template sets `hostNetwork: false`, and the same test fails
on anything else.

The verified profile is GKE Dataplane V2 (`ADVANCED_DATAPATH` in
`enterprise/infra/gcp/environments/cluster.tf`). On GKE, `gke-metadata-server` DNATs
`169.254.169.254:80` to `169.254.169.252:988` in the nat PREROUTING chain.
Dataplane V2 enforces policy before the DNAT, so excepting `169.254.169.254/32`
is enough there. Calico enforces after the DNAT (see
[kubernetes/kubernetes#68078](https://github.com/kubernetes/kubernetes/issues/68078)),
so the DNAT target `169.254.169.252/32` is excepted as well. A Calico cluster is
not a verified profile.

Inventory of Pod kinds (`yes` means the Pod is on the allowlist):

| Pod kind                   | Chart                           | Metadata server | Why                                                                                                                                                  |
| -------------------------- | ------------------------------- | --------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| server                     | `aidash`                        | yes             | Writes Provider Credentials to Secret Manager with its Workload Identity                                                                             |
| worker                     | `aidash`                        | yes             | Signs with Cloud KMS with its Workload Identity                                                                                                      |
| frontend (Nginx)           | `aidash`                        | no              | Serves the web bundle; holds no Google identity                                                                                                      |
| Runner                     | `aidash`                        | no              | Talks to the Kubernetes API with its own ServiceAccount; no IAM grants                                                                               |
| node guard DaemonSet       | `aidash`                        | no              | Local host state and `kubectl exec` from the Runner; no API token                                                                                    |
| gVisor installer DaemonSet | `aidash`                        | no              | Patches Cluster Node labels through the Kubernetes API                                                                                               |
| migration Job              | product chart or GKE controller | yes             | Dedicated migration ServiceAccount. Self-issues its owner certificate and provisions activation. Only migration and server can use the signing root. |
| Execution Pod              | `aidash` (Runner)               | no              | Own namespace; the Runner denies all of its ingress and egress (`aidash-deny`)                                                                       |
| PostgreSQL, NATS           | `environment`                   | no              | Retained state; no IAM grants                                                                                                                        |
| edge (Caddy and admission) | `environment`                   | no              | Public traffic and Firebase helper proxy                                                                                                             |
| activity CronJob           | `environment`                   | no              | Kubernetes API and the Runner only                                                                                                                   |

### Verifying on GKE (needs cloud access; not run by CI)

Run this against a cluster that has `GKE_METADATA` on every pool, with the chart
installed in an Environment namespace `$NS` as release `$REL`. The probes are
throwaway Pods that use a curl image, so they do not depend on the (minimal)
application images. Set `$POOL` to the Environment's node pool name; add a
matching toleration to `--overrides` if the pool is tainted.

```sh
URL=http://169.254.169.254/computeMetadata/v1/instance/service-accounts/default/email
probe() { # probe <name> <service account> <extra label>
  kubectl -n "$NS" run "$1" --rm -i --restart=Never --image=curlimages/curl $3 \
    --overrides="{\"spec\":{\"serviceAccountName\":\"$2\",\"nodeSelector\":{\"cloud.google.com/gke-nodepool\":\"$POOL\"}}}" \
    -- curl -sS -m 5 -H 'Metadata-Flavor: Google' "$URL"
}

# 1. The policy exists and selects only unlabelled Pods.
kubectl -n "$NS" get networkpolicy "$REL-aidash-metadata-egress" -o yaml

# 2. A non-allowlisted Pod times out. Expect: curl: (28) ... timed out.
probe md-denied default ''

# 3. A Pod with the allowlist label and the server's (then the worker's)
#    ServiceAccount receives that account's Google identity.
#    Expect an address like ad...-server@<project>.iam.gserviceaccount.com.
probe md-server "$REL-aidash-server" '--labels=aidash.run/metadata-server=allowed'
probe md-worker "$REL-aidash-worker" '--labels=aidash.run/metadata-server=allowed'

# 4. The real server and worker are labelled, Ready, and unaffected.
kubectl -n "$NS" get pods -l 'aidash.run/metadata-server=allowed'
```

A denied probe that answers means the cluster does not enforce egress policy.
A probe that times out in step 3 means the label is missing from the Pod or a
different policy selects it. Finish by confirming a Provider Credential write
(server) and a signing request (worker) succeed.

The policy also constrains Pods that need the API server. On GKE Dataplane V2,
anetd rewrites an `ipBlock` that contains node addresses into host, remote-node and
kube-apiserver selectors, so a `0.0.0.0/0` with an `except` must be checked, not
assumed. After the apply, confirm each of these still works:

```sh
# 5. The installer DaemonSet labels its node (needs the API server).
kubectl -n "$REL-installer" rollout status ds/"$REL-execution-installer" --timeout=300s
kubectl get nodes -l aidash.run/gvisor   # the execution pool's nodes carry the label

# 6. The Runner creates an Execution Pod (needs the API server).
kubectl -n "$NS" rollout status deploy/"$REL-execution-runner" --timeout=300s
# Run any Python cell through the application, then:
kubectl -n "$REL-sandbox" get pods        # an Execution Pod appears and completes

# 7. The activity CronJob completes (reads the API server and patches its ConfigMap).
kubectl -n "$NS" create job --from=cronjob/env-environment-activity md-activity
kubectl -n "$NS" wait --for=condition=complete job/md-activity --timeout=120s
kubectl -n "$NS" delete job md-activity
```

If any of these fail while the exempt Pods work, the policy is the suspect: delete
`<release>-aidash-metadata-egress` and retry to confirm, then widen it.

## Egress gateway

Set `execution.egress.enabled` and reserve a Service IP in
`execution.egress.clusterIP`. The chart runs the gateway as a Deployment with
its own memory limit, autoscaler and database pool. Read
[Operating the Egress gateway](../../../docs/operations/egress.md) for upgrade
instructions and Egress IP group settings. Workspaces can reach every public
host unless `execution.egress.allowAllHosts` is `false`.

## Previews

Previews (ADR 0068) are off until `preview.enabled` is true. Set `preview.domain`
to a registrable domain separate from the dashboard's public origin; the chart
refuses a shared registrable domain and a local cluster uses `localhost`. The
gateway runs in the API process by default. Set `preview.inProcess` to false to
render it as its own Deployment and turn the API process's listener off; both
modes expose `<release>-preview` on `preview.port`. A ticket URL names
`preview.publicPort` (443 by default). Enable `preview.ingress` for a wildcard
`*.<preview.domain>` Ingress and name its `tlsSecret`.

The gateway's public listener shares the process's open-file limit, which the
process raises to its hard limit at startup. It holds at most 64 connections on
which nobody has been admitted yet, shared by every client, and gives a client
10 seconds to send each request head. A connection whose viewer is admitted
moves to its preview's own slots, 32 per preview and 512 in all, and a
WebSocket keeps its slot until it closes, so a flood of silent connections
cannot cut traffic already admitted. It can still refuse a viewer's next
connection: an admitted keep-alive connection closes after 10 seconds idle, and
a new one competes for the shared slots again. A refused connection gets
`503` with `Retry-After` and `preview_gateway_busy` (shared slots or the total
full) or `preview_connection_limit` (that preview full), unless more than 8
refusals are being answered at once; then it is dropped. Both are counted in
`aidash_preview_connections_refused_total` by `slots` and `outcome`.

The chart renders `<release>-preview-sandbox` in `execution.sandboxNamespace`:
only the gateway Pods of this release may reach an Execution Pod, and only on
`preview.podPort` (the port a Live preview declares; W6 sets it) and
`preview.handoverPort` (default 6080, the Agent Browser's handover screen). Without a
preview domain the dashboard reports Previews unavailable and opens no HTML or
PDF File previews. See
[File previews and Retained versions](../../../docs/file-previews-and-retained-versions.md)
for the user and settings contract.

## Optional execution components

Enable `execution.createNamespaces`, `execution.runtimeClass.create`,
`execution.installer.enabled`, `execution.guard.enabled` and
`execution.runner.enabled` for the complete profile. Every component is disabled
by default. `execution.sandboxImage` must contain an immutable digest. Build it
with `docker buildx build -f runner/Dockerfile .`. Build both trusted targets from the repository root:

```sh
docker buildx build -f runner/control.Dockerfile -t your-registry/aidash-runner:0.1.0 .
docker buildx build -f runner/control.Dockerfile --target pod-base -t your-registry/aidash-pod-base:0.1.0 .
```

Pin `execution.pods.helperImage` to the platform manifest digest of the
static Rust base. Its helper must speak the Runner's Pod helper protocol
major, so roll the Runner and base digests back together. Existing Pods keep
their original helper. Only timed Background processes can
defer an update, for at most 24 hours per Pod UID. Use
`execution.pods.baseApplyImmediately` for urgent replacement.

For internal model Runs, build the `base`, `office`, `browser` and
`data-science` targets of `runner/Dockerfile` from the repository root.
Set the corresponding keys of `execution.sandboxImages` to immutable
registry references. The chart rejects unknown keys and mutable tags.
Keep `execution.sandboxImage` configured for admission and trials. It
also supplies Base when the map has no `base` entry. Make each configured
digest available to the Runner's image source on all eligible nodes.

A Task's `base_image` takes precedence over its Agents' defaults. A Run
pins the resolved image with its first lease. Keep that digest available
when deploying an updated map. A missing variant prevents admission.
The ACP job image is configured separately under
`execution.runner.externalAgentJobs.image`.

Set **separate** `execution.runner.image`, `execution.guard.image` and
`execution.installer.image` values. All three must be built from the trusted
workflow ref, including for fork PR Environments. Never build their code, their
Dockerfile or their chart from deployed PR source. Only the Execution Pod image
may contain that source, using its trusted build recipe. Production controllers
must pin all trusted images by digest: the chart refuses to render an enabled
installer, guard or Runner whose image does not end in `@sha256:<digest>`.
Installer node patch permissions are cluster-wide, so granting them to
source-built code would cross Environment boundaries.

The only verified GCP profile is GKE Standard on Ubuntu/containerd N2 pools with
upstream gVisor; GKE Sandbox and Autopilot are excluded. The installer installs
only the release archive bundled in its image at build time, pinned by version and
SHA-256 in `runner/gvisor.json`; it never downloads at install time, so a new
Cluster Node needs only its image registry. The installer selects the SHA-256 for x86_64 or aarch64 on each node.
Keep `execution.gvisor.version` equal to the bundled version because a version the image does not bundle fails before any host change. The
installer checks the archive SHA-256, validates all archive paths and regular files, writes
every binary (including `gvisor-bin`), verifies a receipt against installed file
hashes, registers containerd's version-2 `runsc` runtime, and restarts containerd
through PID 1 only after configuration changes. It publishes
`aidash.run/gvisor=20260921.0` after verification; the RuntimeClass requires it, so
this admission label decides where new sandboxes start. It also sets
`aidash.run/gvisor-installed=true`, which places the guard and is never withdrawn
once a runtime has been verified. Its ServiceAccount has only cluster-wide `get`/`patch` on Cluster Nodes.

The installer is privileged and rewrites host binaries, so the chart refuses to
render it without a global or Environment `nodeSelector`; select only the dedicated
execution pool. Before replacing a runtime it withdraws only the admission label, so
no new sandbox is scheduled while the guard keeps watching live ones. Kubelet does
not recheck that label for a Pod already bound to the Cluster Node, so the installer
also clears the execute bits of `containerd-shim-runsc-v1`, which every sandbox
start executes; such a Pod fails to start until the verified runtime restores them.
It then waits up to `AIDASH_GVISOR_DRAIN_SECONDS` (3600) for every process running
an installed `runsc`, `gvisor_sentry` or shim to exit, confirming an empty scan once
more after a pause. A running Sentry keeps its old executable
inode, which the guard's `samefile` check would stop recognizing, so the installer
fails without replacing anything if sandboxes remain; it stays fenced and retries
on restart. The new shim is also written without execute bits, whatever the
archive order, and becomes executable only after every runtime file, the receipt
and containerd's configuration and restart are complete. Installers of releases
sharing a Cluster Node hold one host `flock` (`/run/lock/aidash-gvisor-installer.lock`)
from withdrawing admission until publishing it, and write through unique temporary
files. The
installer writes the runtime only under `/usr/local/bin`, so the chart rejects a
custom `execution.paths.runsc` or `gvisorBin` while it is enabled.

The release gets four separate namespaces: the application release namespace,
`<release>-sandbox` (Pod Security `restricted`), `<release>-guard` (the trusted
privileged guard DaemonSet only) and `<release>-installer` (the privileged
installer DaemonSet only; created only while the installer is enabled). Names can
be overridden with `execution.sandboxNamespace`, `trustedNamespace` and
`installerNamespace` but must remain distinct; when several Environments use the
same release name, set distinct namespace and RuntimeClass names. The installer
and runtime ClusterRoles and their bindings are named
`<release namespace>-<release>-execution-*`, so they never collide.
The trusted namespace must contain only the guard; never schedule workloads from
the deployed source there. Kubernetes RBAC cannot constrain exec to
DaemonSet-generated Pod names by label, so its namespace is the boundary.
The Runner gets `get`/`list` Pods and `create` `pods/exec` there, and execution,
`pods/resize` and
NetworkPolicy rights in its sandbox namespace, and `get` on its named RuntimeClass.
It has no rights in the installer namespace, so a compromised Runner cannot exec
into the installer, which mounts the host root. It cannot read Secrets or patch
Cluster Nodes. The guard has no API token.

The Runner runs as a stateless Active-Standby Deployment (`execution.runner.replicas`,
`RollingUpdate`) with its journal externalized to the PostgreSQL `runner` schema
and Object Storage (ADR 0278). It requires Kubernetes 1.37 or later, because
Execution Pods resize their pod-level requests in place; the chart refuses to
render it on older clusters. Task Layers mount Pod-owned CSI Generic Ephemeral
Volumes when `execution.pods.storageClassName` is set and bounded disk `emptyDir`
volumes otherwise. The Runner enrols with the workload issuer on startup.

Task Pods mount the digest-pinned execution image read-only below the read-only base layer and
the writable Task Layer on its PVC. The Runner chooses the image source at startup.
With `execution.pods.imageSource: auto` (the default), it starts a probe on the
execution RuntimeClass and checks the image mount from inside the container.
A working Kubernetes ImageVolume mount selects the OCI volume. Otherwise the
node guard extracts the pulled digest into a node-local cache once and later Pods
mount that directory read-only. Set `imageVolume` to require the probe to pass,
or `nodeCache` to select the cache directly.

The cache backend requires containerd, its node-side `ctr` binary, the privileged
node guard and writable space under `/var/lib/aidash-node-cache` on each execution
node. Set `execution.paths.ctr` to the absolute path of the node's containerd CLI.
The guard uses the image kubelet pulled with the Pod's image credentials.
Images and cached base versions occupy separate directories under the release's
cache root. They share `execution.pods.nodeCacheBytes`, which defaults to 200 GiB
per node. For a hard limit on live writes, provision the release cache root on
a dedicated filesystem or configure a project quota sized to `nodeCacheBytes`.
The guard measures writable package trees, reclaims unused Spaces' package
trees in least-recently-used order, then reclaims unused images and base
versions. If all remaining entries are pinned and the budget is exhausted,
new placements wait with the reason `node cache full`. Running Pods retain their mounts.
To find a waiting placement, run this in the sandbox namespace:

```sh
kubectl get pods -l aidash.run/task-layer -o 'custom-columns=POD:.metadata.name,WAITING:.metadata.annotations.aidash\.run/waiting-reason'
```

The Runner clears the annotation after the node has space.

Each Task and warm Pod mounts its Space's writable `packages/<space-id>/data`
at `/var/cache/aidash-packages` inside the guest. pip, uv, npm, Yarn, pnpm and
Go modules use subdirectories there. Cargo shares its registry and Git cache.
Its credentials, configuration and installed executables stay on the Task Layer.
Package contents stay on the execution node and are excluded from Run checkpoints.
Each Pod also mounts its pinned image and its own Space's Base directory read-only.

**Breaking change.** The Runner accepts Task Pod requests under
`/v3/tasks/<task-id>/` with both server-issued generations. Replacing a Pod
requires a new generation. Each Task starts on its own Task Layer PVC.
The previous per-Space `scratch-*` PVCs stay detached. An explicit Space wipe
or deletion retires the legacy claim. Existing files on a legacy PVC require an
operator export if they are needed after the upgrade.

Execution usage is one complete Pod allocation per Kubernetes Pod UID, including
Python cells that reuse a frozen interpreter. `allocations/<uid>.json` in the
Runner journal retains its allocation context and provider evidence separately
from operation acknowledgement. The start is Kubernetes `status.startTime` (kubelet
acknowledgement before image pulling), and the end is the latest `finishedAt` of
all declared regular and init containers. Command timestamps still serve Completion
Gate runtime and are never allocation billing timestamps. The Runner requests
normal deletion and retains `aidash.dev/allocation-receipt` until all stop evidence
is durable. Deletion uses API-side UID and observed resource-version preconditions;
a replaced or changed Pod stays untouched until fresh evidence permits retry. The
Runner then removes only its own finalizer with a UID precondition. Its sandbox
Role therefore also needs `patch` on Pods.
Isolated operation Pods (document and query jobs) carry the finalizer and their
allocation context from creation, so a Runner that restarts at any point still records
one receipt for each. A Pod whose containers never started leaves no receipt.
Execution stop alone never permits cleanup: the output owner first fsyncs saved
files and their directory, saves the terminal operation, and persists the allocation
cleanup handoff. Python reuse revokes the previous handoff before dispatch; idle
cleanup requires a settled frozen-session handoff. Operation ACK cannot erase it.
An internal durable terminal harvest stamp replays an interrupted handoff after
restart, and recovered Python dispatch revokes the old handoff before starting.

Task Pods use one 20 GiB RWO claim per Task Layer and keep a one-core / 2 GiB
capacity, but their reservation starts at 250m / 512 MiB and follows use: it
grows above 80 % of the request and shrinks from the 10-minute peak, never
outside the 100m / 256 MiB floor and the capacity. Every Task operation carries
its Task and Pod generations.
The Runner observes Pods every 10 seconds. The server advances the generation
after 30 seconds without a renewal. The Runner reports how long
a Pod has run no command, and counts an active time-limited Background process or
Live preview as use. The server does not act on that number: a Run keeps its Pod
until its private files are purged. The warm pool is scoped to a Space and image for 30 minutes
after Task activity. Set `execution.pods.warmPoolSize` to 0–16 (default 2).

A Stint ending enqueues a Task Layer checkpoint in the same database transaction.
With `execution.pods.storageProfile: auto`, local volumes, hostPath volumes and
the TopoLVM and OpenEBS local CSI drivers use blob checkpoints. Other CSI volumes
use reattachment. Set the profile to `local` for another node-local driver or
`network` for a reattachable volume. The checkpoint contains the writable upper
including file metadata, overlay whiteouts and extended attributes. If a Task has
already stopped, a short-lived trusted reader mounts its PVC read-only to export
the upper. If the writer is lost before a local checkpoint can be taken, the
Stint checkpoint records the loss.

For Task Execution Pods, a Runner restart resumes normal commands and Python
sessions in the same Pod. Docker-mode commands become interrupted with an
unknown outcome and remain stoppable. A Runner update waits for foreground
commands before replacing the Pod; background processes stop during replacement.
New commands receive a retryable `pod_updating` response until then.

Authenticated native housekeeping polls `GET /v1/allocations/receipts` in bounded
pages and acknowledges each immutable digest with
`POST /v1/allocations/<uid>/ack` only after the usage sink succeeds. Failed delivery
or acknowledgement is retried independently of Run authority, operation retention
and Workspace purge. Missing or contradictory evidence remains pending; timestamps
are never estimated. The native `runner_allocation_journals` table pins the first
trusted runner instance per Deployment across native replicas and restarts. It is
Deployment configuration retained for the Deployment lifetime, with no Workspace
foreign key. A changed runner instance is unavailable for usage delivery until
the original journal is restored; housekeeping does not automatically repin it.
Keep and back up the journal volume together with native persistence.
The root `allocation-journal` initialization anchor must stay with `instance` and
the `allocations/` subjournal. An initialized root never recreates missing journal
state, including an empty restored directory; restore a verified complete journal
before restarting. Contradictory provider evidence is durably quarantined: its
original immutable receipt remains available for manual recovery, but delivery,
ACK and finalizer release stay blocked until that state is explicitly recovered.
Structured `allocation_usage` diagnostics include the allocation and runner IDs,
pending evidence/cleanup reason, observation age and observation/cleanup attempts.
Observation age is diagnostic metadata and never supplies billable timestamps.

See the Kubernetes [Pod API](https://kubernetes.io/docs/reference/kubernetes-api/workload-resources/pod-v1/)
and [Pod lifecycle](https://kubernetes.io/docs/concepts/workloads/pods/pod-lifecycle/)
for the provider timestamp and termination semantics. An allocation receipt test
with a fake API does not establish actual Kubernetes/gVisor acceptance. Live
preview runtime and its acceptance remain dependent on Issue 405.

With the Runner enabled the chart also renders the application's capability
profile (`<release>-aidash-capability-profile`) and points server and worker at it
through `AIDASH_CAPABILITY_PROFILE`, with `admission: true`. It shares the Runner's
guest/resource limits (without the Runner-only `host_tasks`), configures Object
Storage from `capabilities.storage.type` (`gcs` or `s3`) and
`capabilities.storage.bucket` (required), caps the operation and install
limits at `maximum_seconds`, and names the `<release>-execution-runner:8949`
endpoint, Execution Pod image, RuntimeClass and sandbox namespace. Server and
worker verify the Runner's Cell DNS name and present their Workload Certificates.

The profile keeps guest `processes=128` (16 to 4096, the application capability
profile's range). The Sentry's own host threads share `pids.max` with the guest
children, so the Runner derives that ceiling on each node instead of taking a
static chart value: 90% of `min(threads-max, pid-max)` in proportion to the Pod's
share of node allocatable memory, and the guest limit is one thread for every
three remaining host tasks after reserving 64 for the supervisor.
`maximum_seconds` ranges from 30 (the admission probe's own request) to 600, the
node guard's limit for Python cells. `idle_seconds` is capped at 1800, the guard's
frozen-session deadline, and `output_bytes` at 8 MiB: stdout and PNG displays each
use that budget and are base64-encoded into one result file the guard caps at
24 MiB. `working_bytes` is capped at 1 GiB, the most the guard exports and the
application profile accepts. With
the Runner enabled the release name is limited to 46 characters so
`<release>-execution-runner` fits a 63-character DNS label. The guard
writes and verifies Sentry `pids.max`; `sandbox.py` enforces guest `RLIMIT_NPROC`.
Resource evidence includes both. The guard requires host PID access, containerd,
kubelet emptyDirs with `HostToContainer` propagation, its own retained host state,
and the runtime executables for `samefile` checks. They are seen through directory
mounts, so an installer replacement is visible without restarting the guard: the
directory containing `runsc` is mounted read-only at `/run/aidash-host-runtime`, and
`gvisorBin` at its own path. Every `execution.paths.sentryBinaries` entry must be beside
`runsc` or under `gvisorBin`, and the list must include `<gvisorBin>/gvisor_sentry`:
the pinned runtime runs a split Sentry, and the guard kills only a PID it recognizes.
The Runner requires the guard (`execution.guard.enabled`).
`execution.paths` configures the runtime root, executable paths and cgroup root.
The guard state defaults to `/var/lib/aidash-node-guard/<namespace>/<release>`:
each Node Guard holds an exclusive `watch.lock` and owns only its release's
isolated state directory, so releases sharing a Cluster Node never share state
or scan a shared legacy directory (ADR 0261). The two names are separate path
components because both may contain `-`. The node cache uses the same layout.

The Runner selects the guard on the Execution Pod's recorded Cluster Node and
uses `kubectl exec -i` with the existing stdin/stdout JSON protocol. Old journals
without a Cluster Node/image binding recover it only from a matching live Pod
UID. An absent original Cluster Node, unavailable guard, or replaced Pod never
supplies termination proof; the operation stays uncertain through the existing
recovery path. Accepted code is never replayed by infrastructure.

For disposable local verification of these components, run
`python3 scripts/verify-execution-chart.py --name aidash-155-local --directory private/issue155/local`.
It uses a private kubeconfig, a new kind cluster and upstream gVisor, and deletes
only that cluster after saving health/resource evidence. ARM's archive checksum
is used only for local verification; it does not establish a GKE ARM profile.

### External Agent jobs

Build the ACP worker from `runner/acp.Dockerfile` and set
`execution.runner.externalAgentJobs.image` to its registry digest.
Enable the job manager with `execution.runner.externalAgentJobs.enabled`.
It needs the address of a dedicated CONNECT proxy for the permitted vendor
hosts, which sign-in jobs and Goal judges use. With the Egress gateway enabled,
all other jobs go through that and reach the hosts their Workspace allows. Its Pods mount no persistent volume (ADR 0279). Enable
`preview.enabled` to let the Run's requester sign in through Browser Handover.
The Preview gateway can reach the authentication desktop on
`preview.handoverPort`. Each person's profile is scoped to the selected harness.

Profiles and ACP sessions live encrypted in external storage, and each job
unpacks its own copy. Jobs of one profile run one at a time, because a token
refresh can invalidate the other copies. Jobs that use an API key through the
Egress gateway run at the same time, and so do the jobs of a harness named in
`snapshotHarnesses`. Name a harness there only after a recorded test showed that
a refresh from a copy does not invalidate the stored profile. Sign-in jobs always
run one at a time.
