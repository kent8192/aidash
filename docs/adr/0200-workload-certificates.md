---
status: accepted, with two Workload identities pending owner confirmation (Q91)
---

# 0200. Each Workload proves its identity with a short-lived certificate

Each Deployment has an ECDSA P-256 root for Workload Certificates. Server replicas and the migration Job alone can sign with it. Its location in the settings is independent of the database and the Deployment Key rollover schedule. Cloud and Dedicated use a named KMS key version. Self-hosted installations can keep the key in a private file.

Each issuer keeps its own 24-hour issuing key in memory and renews it with 12 hours left. A Workload generates its own leaf key and receives a one-hour certificate. PostgreSQL and NATS receive 24-hour server certificates. Renewal starts 20 minutes before the earliest expiry in the Workload chain, or 12 hours before it for infrastructure.

## Cell boundaries

The issuer derives the Workload and permanent Cell name from a provisioned binding. Kubernetes validates a fresh projected token with TokenReview for the issuer's audience on every enrolment. Compose gives each starting Workload its own random enrolment key. A leaf request contains a signed public key. A request for a different binding fails.

The subject contains the Workload as its CN. A Cell-bound identity also has the Cell as its OU and a DNS SAN of `<workload>.<cell>.workload.aidash.internal`. Deployment-wide server and migration identities omit the Cell. The issuing CA carries no name constraints. No Cell worker, gateway, Runner or maintenance process receives a signing key.

PostgreSQL checks the full DN against its Cell's login map. NATS maps DNS names to its configured users. HTTP listeners authenticate the chain, then authorize the caller's Workload and compare its Cell with their own certificate. Server and worker may call the Runner. Activity may only read its own Cell's activity.

## Managed maintenance identities

**Pending owner confirmation (Q91).** Alongside server, worker, Runner, Egress gateway, Preview gateway and migration, the managed environment uses two additional Cell-bound identities.

- `memory-recovery` backs up and prunes through `aidash_memory_recovery`. Its column grants allow the existing row locks, and the guard trigger prevents data changes.
- `activity` reads the database as `aidash_observer` and calls `GET /v1/activity` on the Runner. Its permissions include neither NATS nor other Runner routes. The database statistics grant stays on the observer role.

For a seal, the controller closes admission and creates one observation Job. That Job enrols while the ordinary server runs. The controller drains the writers and releases that Job by name. Only then do the observer and collector read their sources. A timeout, an unavailable source or less than five minutes of certificate life at release produces a busy snapshot. A minute Job enrols and observes immediately. Only the named Job's post-drain evidence can authorize a normal seal.

## Starting before the database

The ordinary server starts its issuer before checking the database. It checks the schema every five seconds while PostgreSQL is unreachable or the ledger differs. The application remains unready during this phase.

GKE keeps writers at zero through migration. A bounded Job runs the server image as the server ServiceAccount with `serve --issuer-only`. It serves enrolment without opening a database or broker connection. PostgreSQL, NATS and the Runner can enrol before migration. The migration Job self-issues from the root. Once the ordinary server is ready, the controller removes the bootstrap Job. The two replicas can overlap because each issuing key chains to the same root. The bootstrap Job is excluded from writer and activity counts and expires after one hour.

## Replacing the root

Run `python3 scripts/rotate-workload-root.py` with the phase, `--previous old.pem`
and `--replacement new.pem`. Use `--namespace NS --release RELEASE --kubeconfig PATH`
for Kubernetes, or `--bundle PATH` on the writable public trust volume for a file installation.

1. Run `stage`. Both roots are trusted and the old one still signs. Check that each
   running Workload's material directory contains the two roots before activation.
2. Run `activate` with `--new-key FILE --key-secret NAME` on Kubernetes, or
   `--new-key FILE --key-file PATH` on the file installation. For a KMS issuer
   supply `--kms-version VERSION`. Keep the release values and provisioning source
   synchronized with the new version and bundle before the next deployment.
   The issuer detects the updated root, checks its signature, and self-issues.
   Enrolled Workloads observe the changed trust bundle and enrol immediately.
3. Verify every running leaf against the new root and its presented intermediate,
   including the PostgreSQL and NATS server leaves. Then run `finish` to withdraw
   the old root. Pods that were stopped enrol at their next start.

The emergency recovery target is ten minutes. It requires timing a live Deployment.
