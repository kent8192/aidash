---
status: accepted
---

# 0200. Each Workload proves its identity with a short-lived certificate

Each Deployment has an ECDSA P-256 root for Workload Certificates. Server replicas and the migration Job alone can sign with it. Its location in the settings is independent of the database and the Deployment Key rollover schedule. Cloud and Dedicated use a named KMS key version. Self-hosted installations can keep the key in a private file.

Each issuer keeps its own 24-hour issuing key in memory and renews it with 12 hours left. A Workload generates its own leaf key and receives a one-hour certificate. PostgreSQL and NATS receive 24-hour server certificates. Renewal starts 20 minutes before the earliest expiry in the Workload chain, or 12 hours before it for infrastructure.

## Cell boundaries

Owner decision Q86 makes the API server shared across the Deployment. A Cell-bound Workload receives its own Cell database. Only the server and migration have access to the Cell Directory and multiple Cell databases.

Owner decision Q92 assigns secret attachment to the application server on self-hosted installations and to the broker on Cloud and Dedicated. Egress owns admission, limits and recording. The self-hosted server authenticates Egress by Workload Certificate, checks the destination, attaches the Tenant Secret or OAuth credential and streams the upstream response. The server owns the encrypted store and OAuth recovery and refresh writes. If the attacher cannot serve the request, the gateway returns a broker-unavailable failure. Secret-free requests follow the ordinary Egress path. The product chart sends this hop to port 8444 on ready server replicas. Egress presents its Cell-bound certificate and forwards the original operation credential. The server uses the certificate to select the Cell, checks the live Run, service approval, method and allowed destination, and opens the upstream connection. When a Secret Store and Egress are both configured, the server requires `egress.in_process=false`. An installation with no Secret Store may run its proxy in-process.

The issuer derives the Workload and permanent Cell name from a provisioned binding. Kubernetes validates a fresh projected token with TokenReview for the issuer's audience on every enrolment. Compose gives each starting Workload its own random enrolment key. A leaf request contains a signed public key. A request for a different binding fails.

The subject contains the Workload as its CN. A Cell-bound identity also has the Cell as its OU and a DNS SAN of `<workload>.<cell>.workload.aidash.internal`. Deployment-wide server and migration identities omit the Cell. The issuing CA carries no name constraints. No Cell worker, gateway, Runner or maintenance process receives a signing key.

PostgreSQL checks the full DN against its Cell's login map. NATS maps DNS names to its configured users. HTTP listeners authenticate the chain, then authorize the caller's Workload and compare its Cell with their own certificate. Server and worker may call the Runner. Activity may only read its own Cell's activity.

## Managed maintenance identities

**Owner decision Q91.** Alongside server, worker, Runner, Egress gateway, Preview gateway and migration, the managed environment uses two additional Cell-bound identities.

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

## PostgreSQL row locks on gateway request paths

Revised 2026-12-24 (#1981): `memory_units`, `memory_bank_settings`, `memory_publications`, `memory_run_reads` and `memory_tenant_scope` no longer exist, and neither do the `aidash_lock_*` functions that locked them. Their rows below record the design at the time.

PostgreSQL requires an UPDATE privilege for a SELECT locking clause. The migration uses SECURITY DEFINER functions for read-only relations because Reinhardt cannot express their definition, execution ACL or pinned search path. The schema owner owns the functions. Each names its relations explicitly, limits the predicate to the transaction's Tenant, and rejects a missing Tenant. PUBLIC has no EXECUTE. The ordinary application roles and the named gateway get EXECUTE only on the functions their callers use.

The table records explicit row locks. Writes also take PostgreSQL's ordinary implicit locks. “Shared” means the Tenant branch uses the stated function and the Deployment maintenance branch keeps its existing direct lock. The caller selects the branch from the transaction's typed TenancyScope. Errors propagate. Neither a SQL setting nor an authorization failure selects the direct branch.

| Gateway | Relation                          | Strength                      | Key or predicate                                                                                                  | Gateway writes | Treatment                                                                                        |
| ------- | --------------------------------- | ----------------------------- | ----------------------------------------------------------------------------------------------------------------- | -------------- | ------------------------------------------------------------------------------------------------ |
| Egress  | egress_requests                   | UPDATE                        | Request id, also Tenant on byte accounting                                                                        | Yes            | Direct, ORM saves request record                                                                 |
| Egress  | egress_scope_state                | UPDATE                        | Scratch Space, Tenant, Node                                                                                       | Yes            | Direct, ORM saves state                                                                          |
| Egress  | egress_scope_connections          | UPDATE                        | Connection id, optionally Tenant, Node and Scratch Space                                                          | Yes            | Direct, ORM saves connection                                                                     |
| Egress  | task_executions                   | NO KEY UPDATE                 | Run id and Tenant, nonterminal phase at budget stop                                                               | Yes            | Direct, UPDATE(pending, control, causes, revision, control_revision, control_source, updated_at) |
| Egress  | dependency_outages                | UPDATE                        | Run in open or release members, ordered by id                                                                     | Yes            | Direct, UPDATE(state)                                                                            |
| Preview | core_live_previews                | UPDATE                        | Live Preview id                                                                                                   | Yes            | Direct, ORM saves live-preview record                                                            |
| Preview | dashboard_identities              | KEY SHARE, UPDATE             | Identity id on validation in Tenant scope or disable-if-current in NoTenant                                       | Yes            | Direct, UPDATE(disabled_at)                                                                      |
| Preview | task_executions                   | KEY SHARE, SHARE              | Journal producer Run id, deliverable producer, or Run evidence id. A Run checking its own Journal skips KEY SHARE | Yes            | Direct, UPDATE(causes) on identity disable                                                       |
| Both    | authorization_bundles             | SHARE                         | Tenant policy                                                                                                     | No             | Lock one by Tenant, then read revision and document                                              |
| Both    | registry                          | SHARE                         | Tenant, definition id, version, supported Registry kinds                                                          | No             | Lock one for read_in. Explicit-Tenant read_of in Deployment maintenance retains its direct SHARE |
| Preview | authorization_credentials         | SHARE                         | Active id and subject in Tenant, parent additionally requires parent_id IS NULL                                   | No             | Lock one, preserve expiry and revocation checks                                                  |
| Preview | dashboard_mappings                | SHARE                         | Mapping id for a derived credential, otherwise credential_id                                                      | No             | Two fixed lookups in the credential's Tenant transaction                                         |
| Preview | node_registrations                | SHARE                         | Tenant, receiving Node and source Node                                                                            | No             | Lock one before registration read                                                                |
| Preview | authorization_peer_mappings       | SHARE                         | Tenant, receiving Node, source Node, source subject, enabled                                                      | No             | Lock one before mapping read                                                                     |
| Preview | authorization_threads             | SHARE                         | Tenant, Thread id and live-Thread predicate for the subject                                                       | No             | Lock one. The duty and conducted scalar subqueries take no row locks                             |
| Preview | authorization_threads and threads | SHARE                         | Requester's Thread id, matching Tenant on both rows, live Thread                                                  | No             | Single joined lock, both rows, shared                                                            |
| Preview | threads                           | SHARE                         | Live source Thread id and Tenant for requester proof                                                              | No             | Lock one, shared                                                                                 |
| Preview | tenants and memory_tenant_scope   | KEY SHARE, SHARE respectively | Tenant name, then its optional sharing configuration                                                              | No             | Two single-row locks, shared                                                                     |
| Preview | memory_run_bindings               | SHARE                         | Run id                                                                                                            | No             | Lock one, shared                                                                                 |
| Preview | memory_participants               | SHARE                         | Participant id in binding and authorization                                                                       | No             | Lock one, shared                                                                                 |
| Preview | memory_banks                      | SHARE                         | Bank id resolved from the Unit                                                                                    | No             | Lock one, shared                                                                                 |
| Preview | memory_units                      | SHARE                         | Unit id in the recorded read or source proof                                                                      | No             | Lock one, shared                                                                                 |
| Preview | memory_bank_settings              | SHARE                         | Bank id when checking provider, visibility and expiry                                                             | No             | Lock one, shared with retention and decay                                                        |
| Preview | memory_publications               | SHARE                         | Publication id in a source or source-revision check                                                               | No             | Lock one, shared                                                                                 |
| Preview | memory_journal_proofs             | SHARE                         | Proof id derived from Run id and inclusive sequence bounds                                                        | No             | Lock one, shared                                                                                 |
| Preview | run_context_events                | SHARE                         | Run id, inclusive sequence bounds, ordered by seq. Existing evidence cap is 10,000                                | No             | Return locked seq, event, digest in one statement, shared                                        |
| Preview | memory_run_reads                  | SHARE                         | Run id, limit max_graph_visits + 1                                                                                | No             | Return locked unit_id, revision, source_references in one statement, shared                      |
| Preview | invocations                       | SHARE                         | Run id, limit max_graph_visits + 1                                                                                | No             | Return locked status in one statement, shared                                                    |
| Preview | invocations                       | SHARE                         | Completed idempotency key with a non-null connection id                                                           | No             | Lock one, shared                                                                                 |
| Preview | oauth_connections                 | SHARE                         | Active connection id and Tenant, for external-source disclosure                                                   | No             | Lock one                                                                                         |
| Preview | messages                          | SHARE                         | Message id and Thread id                                                                                          | No             | Lock one, shared                                                                                 |
| Preview | human_requests                    | SHARE                         | Request id and Thread id for human-response evidence                                                              | No             | Lock one, shared                                                                                 |
| Preview | drive_versions                    | KEY SHARE                     | Tenant, drive id, selected or introducing version                                                                 | No             | Lock one                                                                                         |
| Preview | drive_entries                     | SHARE                         | Tenant and drive, entry id and digest, version within its snapshot membership                                     | No             | Lock one                                                                                         |
| Preview | authorization_remote_grants       | SHARE                         | Grant id for received semantic evidence                                                                           | No             | Lock one                                                                                         |

Dashboard sessions have an UPDATE(revoked_at) on disable. A Preview viewer has no dashboard HTTP session. Its ticket consumption updates used_at and session traffic updates served_bytes and last_seen_at. Egress daily usage updates sent_bytes, received_bytes and cost_nanocredits. Egress never writes dashboard_identities. Registry seeding, Run admission, learning new evidence, and memory invalidation have independent writer paths.

Preview startup loads the configured database and verifies its ledger, opens its own pool, constructs the Store, dashboard policy, federation client and Preview limits, and binds its listener. It needs no registry seeding or attachment backfill.

The memory policy lookup takes the Registry read_in path when its typed lease has a Tenant and the read_of path for Deployment maintenance. AuthorizationBundle reads and Thread ownership checks use the same split for shared callers. In particular, the retention and decay workers open a Deployment transaction before calling bank_settings::get. The typed transaction also reaches the binding, sharing, publication and evidence readers in the table. A gateway that sets aidash.scope to deployment itself still needs PostgreSQL UPDATE privilege to take a direct lock.

When Egress refreshes a person's OAuth Connection it updates an existing row under the owner lock. Its UPDATE grant covers pinned_version, scopes, access_expires_at, state, updated_at and revision. The secret value lives in the credential store, and the database holds its pin and refresh metadata. Preview's disclosure check still takes the fixed oauth_connection SHARE lock. Connection creation, ownership, provider selection and deletion remain server operations.

Superseded OAuth token versions are retained until the server's next maintenance visit. The existing Provider Credential reconciliation pass checks a separate page of 25 active OAuth Connections and sleeps 60 seconds between pages. With the connection owner's lock held, it reads the current revision and pin again and checks that the pinned version exists. It leaves every version in place when it sees a newer one that could belong to an uncertain refresh. Otherwise it destroys only older versions. Egress can broker and refresh a managed Connection without Secret Manager version lifecycle rights.

### Lock choice at shared query sites

The transaction carries the TenancyScope it was opened with. The Tenant branch invokes the named fixed function (each name below has the aidash*lock* prefix). Only an explicit Deployment scope chooses the direct query. Missing scope and NoTenant fail the Tenant check. Database errors propagate.

| Rust site                                                                   | Tenant function                                     | Deployment operation                                                     |
| --------------------------------------------------------------------------- | --------------------------------------------------- | ------------------------------------------------------------------------ |
| Authorization::load_with_mode and deployment_administrator::thread_tenant   | policy                                              | Direct policy SHARE after resolving the Thread's Tenant                  |
| visibility::threads::{locked_thread_owner, owner}                           | thread_owner                                        | Direct SHARE on the Thread owner                                         |
| native_memory::definition via registry::definition_where                    | definition through read_in                          | Explicit-Tenant read_of takes direct SHARE                               |
| bank_settings::get, including units::unexpired                              | bank_settings                                       | Direct SHARE on bank settings during retention/decay                     |
| bindings::load                                                              | run_binding, participant                            | Direct SHARE on the binding and participant                              |
| units::load and units::authorize_inner                                      | unit, bank, participant                             | Direct SHARE on the selected Unit, Bank or Participant                   |
| sharing::for_lease                                                          | tenant, sharing                                     | Direct KEY SHARE on Tenant and SHARE on its sharing row                  |
| sharing::requester::may_read                                                | requester, source_thread                            | Direct SHARE on the requester join or source Thread                      |
| publications::{retained_source, source, check}                              | publication                                         | Direct SHARE on the Publication                                          |
| journal_proofs::load, disclosure::message, learning::human_response         | journal_proof, message, human_response              | Direct SHARE on the proof, Message or human request                      |
| units::sources_in_reader                                                    | journal_range, run_reads, invocation_statuses       | Original ordered or bounded direct SHARE set query                       |
| external_memory::{require_connection, source}, remote_memory_reads::visible | oauth_connection, external_invocation, remote_grant | Direct SHARE on the Connection, Invocation or Remote Grant               |
| drives::repository::memory_file                                             | drive_version, drive_entry                          | Direct KEY SHARE on selected/introducing versions and SHARE on the entry |
