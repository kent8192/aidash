# Distributed transaction contract

This guide describes the cross-Node transaction protocol and the [mutations you can submit](#manifest-mutations). The [original acceptance design](https://github.com/kent8192/aidash/blob/d4cf0cf1ed316b7ce58260cc71d0a1456715fe3e/docs/design/2026-09-28-transaction-acceptance.md) records the scope of FR-TX-001. The [Kubernetes acceptance guide](operations/transaction-acceptance.md) describes the current test procedure and identifies the builds covered by recorded results.

Each participant receives only its own part of a manifest ([ADR 0151](adr/0151-each-transaction-participant-receives-only-its-own-part.md)). Withdrawing a participant's permission therefore never exposes its targets to another participant.

## Protocol and isolation

Each immutable manifest identifies a global UUID, coordinator, exact ordered participant set, serializable isolation, deadline and typed mutations. Only the coordinator holds it. A participant holds a share: the header (ID, coordinator, isolation, deadline), every participant's seal and its own part. A part carries a random value derived from the coordinator's per-transaction seed, an HMAC of the manifest under a key derived from `core.secret_key`, so a resubmission seals the same way; its seal is the SHA-256 of the part and lists one claim (the SHA-256 of `complete_task:<task>` or `finish_run:<task>`) per Task completion and Run finalization. The transaction digest is the SHA-256 of the header and every seal. A participant checks its own part against its seal, and checks a paired obligation (a delegated completion and the executor's Run finalization) through the counterpart's claims. Thread, task and execution mutations specify expected revisions. Unknown mutation kinds, including ordinary external tools and A2A effects without a transaction participant, are rejected before admission.

Coordinators reserve participating Nodes in ascending order of Node address. A Deployment-wide visibility barrier is deliberately coarse: ordinary operations retain a shared database lease; reservation takes its exclusive counterpart and persists the transaction ID before releasing the database lock. New ordinary operations return a retryable unavailable response while this durable reservation exists. Short lock attempts do not queue behind a reserving transaction, preventing nested federation calls from creating a lock-order cycle.

Only after every Node is reserved does preparation validate all local mutations inside a serializable SQL transaction and roll back its speculative changes. The manifest and prepared vote persist. The coordinator records an immutable commit or abort decision before sending finalization. Participants apply committed mutations and their events in one local transaction while retaining the visibility barrier. After every participant durably acknowledges application, the coordinator persists a visibility decision. Participants may then release their barriers. A delayed Node returns unavailable rather than an older state; it already holds the committed data before any participant exposes new data.

Deadlines permit the coordinator to choose abort only while undecided. Participants never infer abort from a timeout or missing coordinator. A committed transaction continues recovery without expiry. Repeated messages must match the original share and digest, and finalization reads the coordinator's durable decision, which a participant receives bound to the digest and without the manifest. No compensation can replace an irrevocable commit. Active and aborted recovery use separate loops and connection capacity; unreachable aborted history cannot occupy the active loop. This guarantee assumes retained durable state. Permanent loss or inconsistent backup restoration requires the separate Issue #73 contract.

New participant reservations require a deadline between one second and one hour in the future, measured against the database clock. An expired `RESERVED` participant releases its visibility gate and records an abort; a `PREPARED` participant continues to follow the coordinator's durable decision.

## Runtime boundaries

The visibility lease covers ordinary management and federation requests, Registry-backed discovery, worker steps including effects and journal persistence, generation reconciliation and outbox publication. SSE reacquires it for each read/delivery boundary. Database statement triggers additionally reject ordinary writes during a reservation, including writes to empty tables. Future application-table migrations must install the same guard. Transaction control/status, authenticated session identity and health remain available for recovery. Control queries have separate database capacity so ordinary callers cannot starve finalization.

Pending application requests return HTTP 503 with `Retry-After: 1` and `x-aidash-transaction-pending: 1`. A refused Authority Change is a different `503`, with `{"error":"POLICY_BUSY"}`, its own `Retry-After` and `x-aidash-policy-busy` set to the same seconds, so that a peer whose client keeps no error body still recognizes it (see [authorization](authorization.md)). Federation workers preserve their ordinary failure budget for this explicit condition; unrelated 503 responses retain normal failure/retry handling.

Transaction RPCs run outside the ordinary visibility barrier. A temporary database lock refusal returns HTTP 503 with `Retry-After: 1` and no pending header. An occupied gate still rejects a scoped reservation. Once reserved, a participant can report a lost gate as a conflict. A pending reply during preparation leaves the vote unchanged and the coordinator retries until it receives a definitive response or the deadline expires.

Administrative database access is outside the application protocol. Whoever runs the Deployment must not edit application rows or transaction records manually during an unresolved transaction. Transaction-aware runtime processes must be rolled out before accepting manifests. A mixed-version deployment requires evidence for the actual distinct, compatible runtime pair; same-binary retagging supplies no upgrade evidence. Removing the authority migration refuses pending coordinator or participant work; intake must be quiesced before downgrade.

Visibility is defined per application operation. Separate reads do not form a global multi-read snapshot. Durable events and mutations are applied once; delivery may repeat the same event identity and requires consumer deduplication.

## Authority and acceptance

A Deployment Administrator holds no Tenant authority (ADR 0102). It can read the local participant inventory (`GET /api/transactions/participants`) and a Tenant's transaction revocations. Submitting, listing, reading or aborting a transaction as a Deployment Administrator returns HTTP 403. Authorized subjects can submit Thread renames, Task completions and paired Run finalizations, and read and abort the transactions their authority covers.

Scoped submission requires `transaction.submit` plus the underlying permissions. Renaming a Thread requires both `thread.read` and `thread.update`. Task completion uses the stored Task owner and requires `task.complete`. Run finalization inherits the stored execution chain and checks the intersection of its permissions. Source policies additionally authorize `transaction.submit` or `transaction.read` on foreign resources identified as `<Node address>:<resource UUID>`. Each receiver requires an explicit Peer Mapping of the source Node and subject, at the receiving Node, to a live local credential and independently evaluates its local policy.

Metadata-only preflight contains the transaction ID and digest, origin identifiers, recipient list and local target identifiers. It omits the proposed Thread title and Completion Message text. Every participant must authorize `transaction.submit` for its local targets before the coordinator persists the manifest. A denial rejects the whole submission. Immutable preflight bindings prevent changing the identity, recipient set or target definition under the same ID.

Preflight and coordinator submission are not Participant admission. Each new reservation rechecks live source authority, the mapped receiver's credential/policy/chain and the Node Registration's `atomic_transactions` trust. The receiver commits its reservation while retaining the local authority locks. Source authority attempts are durable before Federation I/O; the receiver retrieves a proof bound to the exact origin and manifest metadata. A lost reply remains an unknown outcome until a durable participant result or abort tombstone is reconciled.

Revocation denies new admissions. Credential and policy changes return HTTP 202 with `pending_transactions` when an issued reservation still has an unknown outcome; this is not completed revocation. The Deployment Administrator can poll `/api/authorization/{tenant}/transaction-revocations`, or retry credential revocation, until those outcomes resolve. Admitted obligations survive subject, mapping and registration revocation. Transport still verifies the sending Node's Federation token: a disabled registration or a changed Deployment Key can block recovery until restored for the same Node.

Policy inspection/evaluation, credential revocation, Peer Mapping changes and transaction recovery remain available during a barrier. Their database exception permits authority metadata and audit writes only. Issuing credentials, catalog changes and ordinary resource reads/writes remain gated.

Only the initiating subject with current access to every target can inspect the full transaction. Abort additionally requires `transaction.abort` and an undecided coordinator. New subject requests fail promptly with the explicit retryable 503 marker when a reservation is busy. Exact-ID retries retain the existing transaction. If a remote busy reservation is found after submission, undecided scoped work aborts and reconciles all participants. A 503 from an unrelated Node never proves that admission was rejected.

The [FR-TX-001 requirement](https://app.notion.com/p/3e172fa877aa8096bca5c8d8c2c73b24) and [Issue #40](https://github.com/kent8192/aidash/issues/40) describe the acceptance matrix. It covers two independent databases, commit and abort, conflicting manifests, stale revisions, immutable decisions, interruption and restart at each durable phase, partitions, duplicate or delayed messages, and visibility across requests, workers and streams. The tests below cover a subset of this matrix.

## Management workflow

The Japanese/English Transactions page lists authorized coordinator decisions, participant acknowledgements, deadlines, wait reasons and durable history. Subjects can review, submit, inspect and abort transactions within their current authority. Deployment Administrators also inspect the Deployment-wide participant inventory, which shows each local participant's share. A committed transaction cannot be aborted. Session identity, transaction controls and the Deployment Administrator's authority page remain usable during a visibility reservation. Revoked transaction details and unavailable ordinary cached data are hidden.

An authorized subject's abort request competes with commit for the first durable decision. The coordinator can record the abort while recovery holds a transition lease for Federation I/O. Repeated aborts retain one decision and audit record. A commit that wins the race returns a conflict to the abort caller. Participant finalization remains asynchronous.

Register the participating Nodes on each other with `atomic_transactions` set. Scoped participants also need explicit mappings and the permissions above. Include the coordinator among the participants, sort unique Node addresses in ascending order and use at most one Node per Deployment. Set the deadline between one second and one hour ahead of the database clock.

`POST /api/transactions` returns HTTP 202 when the coordinator has durably registered the manifest. Participant admission and preparation can still fail. Poll `GET /api/transactions/{id}` until `transaction.complete` is true, then read `transaction.decision`. A completed transaction can have either decision, `COMMIT` or `ABORT`. Only `COMMIT` applies the mutations.

## Manifest mutations

Put each mutation in the target participant's `mutations` array. Set `expected_revision` to the current nonnegative revision of the resource being changed. Each participant can change a given resource only once per manifest. The [manifest types](../crates/aidash-domain/src/transactions.rs) define the accepted fields.

### Rename a Thread

The only Thread mutation changes its title. Supply the UUID of an open, undeleted Thread, its current revision and a nonblank title. For example, this entry renames a Thread at revision 3 to “Release checklist” and advances its revision to 4 on commit.

```json
{
  "kind": "thread_title",
  "thread_id": "00000000-0000-0000-0000-000000000002",
  "expected_revision": 3,
  "title": "Release checklist"
}
```

### Complete a Task or finish a Run

- `complete_task` takes `task_id`, `expected_revision` and nonempty `text`. The Task must be running, have an owner, and have no Goal or unfinished children. Completion posts one Completion Message using `text`.
- `finish_run` takes `run_id`, `task_id` and the Run's `expected_revision`. The Run must belong to the specified Task and be in the tool-call phase with no active lease, cancellation or outstanding tool calls.

Delegated task completion must include the corresponding execution finalization on its recorded execution Node; execution finalization must include completion on the recorded home Node. Preparation invokes only the same SQL mutation code used at commit. Ordinary tool calls, provider requests and nonparticipating A2A side effects cannot be embedded in a manifest.

Run `scripts/test-transactions.sh` for protocol, subject and real-process regressions. It selects this checkout's executable explicitly so another worktree's shared Cargo target cannot change the tested runtime. Run `scripts/test-cluster.sh kubernetes transactions` for disposable cluster acceptance. The separate `platform` profile retains the ordinary orchestration journey.

## Evidence inventory

| Boundary                  | Evidence                                                                                                                                                                        |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Admission                 | Immutable/idempotent UUIDs, conflicting definitions, unknown external mutation rejection before work, and subject credential rejection                                          |
| Two independent databases | Commit/abort, stale revisions, opposing coordinators, immutable decisions and exactly-once local updates/events                                                                 |
| Visibility                | Ordinary APIs, discovery, workers, SQL statement guards and an already connected SSE stream remain gated during partial application                                             |
| Recovery                  | Fresh pools/HTTP services; real server SIGKILL before/after protocol persistence; real worker SIGKILL after COMMIT; duplicate/delayed messages                                  |
| Authority                 | Subject/mapped credentials, source/receiver revocation, Peer Mapping and Node Registration revocation, unknown admission replies, disclosure denial and stored execution chains |
| Deadlines and fairness    | Undecided deadline abort and progress of later local work behind 33 unreachable aborted transactions                                                                            |
| Dashboard                 | Review/submission, partition wait, reload during a reservation, abort, completed commit and stale-revision abort in Japanese/English                                            |

The [historical evidence register](history/transaction-acceptance.md) identifies the September images, distributions, results and exclusions. Each result applies to its recorded inputs. Consult the [release requirements](operations/nonfunctional-release.md) before claiming support for a deployment profile.

The local locking and isolation mechanics use PostgreSQL's [explicit locking](https://www.postgresql.org/docs/17/explicit-locking.html) and [serializable transactions](https://www.postgresql.org/docs/17/transaction-iso.html). The durable cross-Node decision and visibility protocol is implemented by Aidash.
