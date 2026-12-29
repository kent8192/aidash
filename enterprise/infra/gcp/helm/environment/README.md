# GCP Environment dependencies

This chart is the GCP companion to `deploy/helm/aidash`. The lifecycle
controller installs it as release `env` in each Environment's `aidash-<id>`
namespace from the trusted checkout. It renders two stateless Deployments with
zero persistent volume claims (ADR 0276):

- **NATS Memory JetStream** (`<release>-environment-nats`): runs with
  `StorageType::Memory` and `DiscardPolicy::New`. Nonproduction runs 1 replica
  and production runs 3 replicas with Raft cluster routes (`port: 6222`), with
  no persistent disks.
- **Caddy edge** (`<release>-environment-edge`): terminates TLS using a
  read-only `kubernetes.io/tls` Secret (`edge.tlsSecret`) for both fixed hosts
  and random preview hosts (`*.preview.aidash.run`), proxies directly to
  `edge.backend:8080`, and applies `Referrer-Policy: no-referrer`,
  `Content-Security-Policy: frame-ancestors 'none'`, and
  `X-Frame-Options: DENY`.

PostgreSQL runs on Cloud SQL for PostgreSQL 17 over Private IP (ADR 0277), so
this chart renders no database workload. Automatic 60-minute idle shutdown, the
`activity` CronJob, `aidash-infra-observer`, and the `edge` `admission` sidecar
are retired (ADR 0276).

`metadataServerEgress.enabled` (default `true`) renders
`<release>-environment-metadata-egress`, which denies egress to the GKE
metadata server (`169.254.169.254/32` and `169.254.169.252/32`) to every Pod
without the `aidash.run/metadata-server` label.

```sh
helm template env enterprise/infra/gcp/helm/environment --namespace aidash-develop \
  --set edge.hostname=develop.example --set edge.backend=app-backend \
  --set edge.tlsSecret=aidash-edge-tls
```
