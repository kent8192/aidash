# Statements have one time limit and a client deadline behind it

Amended by ADR 0124 (2026-11-09): temporary database failures in vector lookups wait without consuming a Run attempt.
Amended by ADR 0153 (2026-11-28): units of work no longer hold read leases; the `atomic_gate` writer waits for the transactions in flight under them.
Decided on 2026-11-05 in the #728 grilling. Server and worker connections set `statement_timeout`, 5 minutes by default, and nothing else that limits a session. A wrapper around Reinhardt's `DatabaseBackend` and `TransactionExecutor` adds a client-side deadline 30 s later, which fires only when the server does not answer. A statement that hits either limit is a temporary database error: the Run waits and resumes, and it counts towards no failure limit.

The two limits answer different failures. A live server enforces `statement_timeout`, including time spent waiting for locks. A server that vanished cannot, and SQLx sets no TCP keepalive, so without the deadline a query can wait for that reply for ever.

Each connection also asks Postgres to notice a vanished client within about 30 s (`tcp_keepalives_*`, `tcp_user_timeout`), so a dead backend's row locks do not last for the operating system's default of hours. `after_release` has a 5 s limit, because SQLx gives returning a connection no limit and a dead connection would keep its pool slot.

## Exempt

These run with neither limit, because their length comes from the design:

- The `atomic_gate` writer. It waits for every transaction in flight under a Visibility Epoch (ADR 0153), and one can stay open through a slow tool call under the Run authority lease.
- Deletes with no row limit: Tenant purge rows and audit history, `core_blob_references`, Node purge rows and `memory_history`. #744 splits them into batches and removes this exemption.

`aidash migrate`, maintenance commands, host commands (`issue-subject-credential`, Secret Store recovery) and the Observer have no limit either. A stall in any of these is seen only through `aidash_background_service_pass_age_seconds`, and only if it runs inside a background loop.

## Considered Options

- **`lock_timeout`.** Rejected: every authenticated request takes row locks, and a lock timeout in a transaction participant can abort a scoped transaction.
- **`idle_in_transaction_session_timeout`.** Rejected: the Run authority lease idles on purpose through tool calls, and a killed transaction loses its locks with no error. (Until ADR 0153, read leases also idled through inference and whole HTTP handlers.)
- **A fork of SQLx with TCP keepalive.** Rejected by the owner: it would detect a vanished server in about 30 s rather than 5 min 30 s, but every SQLx update would have to carry the patch.
- **A proxy beside each Pod that holds the keepalive.** Rejected: one more part in Compose, Helm and every Self-hosted install, and TLS host name checks would see the proxy.
- **A time limit on one pass of a background loop.** Rejected: a pass can hold a Runner call of up to 1900 s and has no limit on rows, so no limit is safe.

## Consequences

- A new default method on either Reinhardt trait bypasses the wrapper without a compile error, so check `server/src/database/limits.rs` on each Reinhardt update.
- Enterprise auth and marketplace set the same limit and keepalives but have no client deadline, because they do not use the wrapper. Both limit `after_release` to 5 s.
- A connection lost during `COMMIT` leaves the outcome unknown, as any lost connection does.

## Amendment for independent background sweeps (#1734)

A transaction opened in a bounded maintenance attempt uses a local
`lock_timeout` of 1 ms, the shortest positive PostgreSQL interval. This
covers implicit locks such as foreign keys and triggers and calls into
shared writers. Use NOWAIT for required rows and try advisory locks or
SKIP LOCKED for independent candidates. The owner yields a busy attempt
to the next pass. A required row remains required.

The scope covers Task Layer maintenance, warm Pod and pressure
reconciliation, activation recovery and Work Queue evaluation. It follows
the Rust future, without changing unrelated requests or spawning a timer
that can interrupt Runner calls. Commit or rollback restores the connection
setting. Statement and client deadlines still apply.

The operator can compare `aidash_sweep_duration_seconds`,
`aidash_sweep_skips_total`, `aidash_sweep_oldest_eligible_seconds` and
`aidash_sweep_recoveries_total` by stage. Age starts when this process
first observes an eligible candidate being passed over. It is a lower
bound and resets on restart. The subject identifies the affected work.
A missing candidate in a locking query can also mean its eligibility
changed. Neither that observation nor SQLSTATE 55P03 identifies a holder.

Warn on the first repeated observation at or beyond one minute and group
subsequent warnings by stage and subject once per minute. A gap longer
than a minute breaks the streak. A successful revisit records recovery.
These observations never advance a retry deadline, consume an attempt or
notify a Conductor. Provider result receipts and explicit foreground
admission keep their existing transaction policy.

## Tool placement under authorization (#1746)

Tool placement on a separate Control connection tries the Space advisory
lock and requests required rows with NOWAIT. PostgreSQL can also acquire
locks inside an insert, a foreign key check or a nested write. For that
allocation transaction only, set a transaction-local one millisecond
`lock_timeout` as a backstop. Either commit or rollback restores the
connection setting. Leave the statement and client deadlines unchanged.
A busy placement returns the original lock error to the owner, which
must release the protected attempt before reconsidering the request.
