# v0.1.0 nonfunctional release requirements

This draft defines checks and evidence. Issue #73 tracks the outstanding
decisions and results. No release candidate passes by meeting a local
fixture's defaults. Record each run's Git revision, image digests,
environment, date, responsible person, report location, and outcome.
Keep failures and omissions visible.

## Deployment and workload (NFR-PROFILE-001)

Use fixture credentials and disposable data in Compose and kind. For a
release claim, record the manifest, resource limits, region, network,
PostgreSQL and storage settings, model routes, Worker limits, and KEDA
configuration. Agree on seeded volume, concurrent sessions, Workspaces,
Tasks, and Runs. Exercise those limits together. Include two independent
Workspaces and run the [isolation checks](database.md).

## Latency and throughput (NFR-PERF-001)

Agree on p50, p95, p99, sustained successful requests per second, and
error limits for each journey. Cover authenticated reads, Task changes,
Board updates, search, and stream connection and replay. Measure model
and external tool latency separately. Include admission, queueing,
database time, and response serialization in service latency.

Use fixed data and an agreed warm-up and steady-load duration. Repeat at
least three times. Record request counts, successes, 4xx and 5xx responses,
timeouts, latency distributions, and resource saturation. Check every
agreed limit in each repetition. Keep the [Plugin benchmark](../evaluation/plugin-benchmark.md)
separate from HTTP load testing.

## Availability (NFR-AVAIL-001)

Set the monthly availability target, error budget, maintenance treatment,
and probe schedule per deployment. Check a complete authenticated journey.
A healthy listener alone cannot establish availability.

Interrupt PostgreSQL, the broker, the identity provider, a model route,
and storage independently. Check readiness, blocked writes, outstanding
delivery, and recovery after each interruption. Check that access failures
cannot disclose stale results. [Exercise KEDA](worker-activation-verification.md)
and record the delay from actionable demand to the first Worker step.
Reconcile durable outcomes with what users see.

## Backup and restore (NFR-DR-001)

The decisions in #435 cover zone loss with regional disks and failed
updates with a quiesced pre-update backup. Region loss remains an accepted
risk. For a failed update, the recovery point is the update start with
no acknowledged writes after the seal. The recovery time target is two
hours from the fault. Restore that backup only before any writer resumes.
After that point, repair forward. A zone loss can interrupt service during
rescheduling and disk reattachment. Verify standby capacity in a real
cluster. The daily backup targets of 24 hours of data loss and four hours
of recovery remain conditional on #433.

1. Before production activation and quarterly thereafter, perform the
   [isolated restore drill](../../enterprise/docs/operations/pre-update-restore-drill.md).
   Record backup IDs, timestamps, last acknowledged writes, receipt
   positions, and exact expected Task, Run, and Artifact contents.
2. Restore the PostgreSQL database, matching object storage, and
   configuration into an isolated environment. Recover secrets separately.
   Restore broker state or prove replay from the durable records.
3. Reconcile current membership, credential revocation, deletion records,
   and [Workspace Memory](home-ledger-recovery.md) before serving reads.
   Check allowed and denied access, file digests, search, outstanding
   deliveries, and [operation receipts](egress.md#reconcile-an-unknown-outcome).
4. Record the last recovered write, elapsed time, missing and extra
   records, failed checks, and manual actions. Stop the recovery clock
   only after authorized reads, writes, execution recovery, and search pass.

## Retention and deletion (NFR-DATA-001)

Set retention periods, legal holds, and deletion deadlines for each data
class, including logs and backups. Test expiry, withdrawal, failed
cleanup, retry, and restore. Track recoverable copies in each store.
Reapply identity erasures after restoring an earlier snapshot. Check that
withdrawn items disappear from reads before any delayed index rebuild.
Retain unresolved operations, pending delivery, and required accounting
records. Workspace deletion must purge the Workspace's secrets.

## Credentials and isolation (NFR-SEC-001)

Check TLS across trust boundaries, encryption at rest, backup key ownership,
and least privilege for monitoring and restore identities. Keep secret
values out of Git, logs, and test evidence. Exercise [credential
rotation](provider-credential-security-completion.md), Workspace separation,
and revocation during an active transfer. Repeat after recovering an older
snapshot.

## Alert acceptance (NFR-OBS-001)

Compare [HTTP telemetry](http-observability.md) with sanitized logs.
Include rate limits, timeouts, active streams, demand, Worker retries,
database saturation, model latency, undelivered outcomes, pending cleanup,
backup age, and restore failures. Keep identities and raw paths out of
metric labels.

For each alert, agree on a threshold, duration, severity, destination,
responder, and acknowledgement deadline. Inject faults, including a
failed backup or restore. Record detection time, delivery, acknowledgement,
runbook, and resolution. A metric alone cannot establish alert delivery.
