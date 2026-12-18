# The server never calls a model or embedding provider while a database transaction is open

Decided on 2026-12-17 in #1823. This applies [ADR 0219](0219-the-server-never-calls-the-runner-while-a-database-transaction-is-open.md) to model and embedding providers. It relies on the transaction ownership rules of [ADR 0220](0220-local-transactions-have-one-owner-and-publish-events-at-commit.md).

## Context

On the OCR rig, a reader Run stopped for 24 minutes. Its four Offload Extraction jobs each failed after 180 seconds with `engine_unavailable`, eight times in a row.

Each memory engine job held one lease from claim to completion, and the model call ran inside it. The lease held:

- the Thread row (`FOR NO KEY UPDATE`);
- the Run row (`FOR KEY SHARE`, taken by the evidence check);
- the Journal rows (`FOR SHARE`).

The extraction used a Plan Connection. Resolving it records the Run's disclosure in a second transaction, which locked the Run row `FOR UPDATE`. That lock waited on the job's own `KEY SHARE`, and the job waited on the provider call. One side of this cycle was an await inside the server process, so PostgreSQL saw only a session `idle in transaction` and never reported a deadlock. The model call timed out, the job rolled back, and the next job repeated the same wait.

Other paths call providers inside transactions in the same way:

- Run recall and recall at Task start;
- Run semantic search;
- index embedding;
- the direct memory API;
- the Drive personal index.

## Decision

1. **No model or embedding call, and no provider credential resolution, while the calling task holds a database transaction.** A call can take minutes. Locks held across it stall every session that needs the same rows, and a wait inside the process can close a cycle PostgreSQL cannot detect.
2. **Memory engine jobs run in three phases.** Every job kind shares this shape.
   - **Read.** A short transaction checks the claim, the job's authority, its input and its sources, then commits. It does not take the Thread's write lock.
   - **Call.** The model or embedding call runs with no transaction open.
   - **Write.** The job restores its authority and takes, in order:
     1. the Thread's `NO KEY UPDATE` lock;
     2. the job row `FOR UPDATE` with its claim and `state = 'running'`;
     3. the provider binding;
     4. the Run or Duty authority, again.

     The job then rechecks its sources against the current rows and publishes. Its completion must update exactly one row.

   A job that calls a model more than once, such as Closing Extraction or Observation consolidation, gets one write phase per call. Each call's operation id is deterministic, so a retry replays the facts already published and adds nothing twice.

3. **A lost claim publishes nothing.** If the write phase cannot confirm the claim, the job stops without writing. The model's answer stays in `memory_model_operations`, so the next claimant replays it without a second provider request or a second charge.
4. **A change during the call is retried, not blocked.** A conflict raised after the job reopened a transaction, for a call or to take its write locks, means another writer moved its sources in between. The attempt ends `pending` with `sources_changed_during_call`. The next attempt reads the sources again; if they no longer qualify, its read phase blocks the job as before. Sources still changing on the job's last attempt block it, as a change found before the call does, so discovery can revive it.

   An Observation decides between adding, correcting and skipping only after its derivation call, against the rows it finds then. It also checks that the group it read before its calls is still complete. If another job has meanwhile published an Observation over some of the same sources, writing the older group would narrow or duplicate that Observation. The job retries instead, and its next attempt reads the larger group.

5. **A Plan Connection's disclosure is serialized by an advisory lock.** The lock is `pg_advisory_xact_lock` on `plan-disclosure:<Run id>`. It no longer locks the Run row, and it reads the Run's columns without a lock. The provider container pin locks the Run row `FOR NO KEY UPDATE`, because it changes no key.
6. **Three guards keep it so.**
   - **Shape.** `MemoryScope::leave` commits before a provider call and `MemoryScope::reenter` reopens after it. The functions that call a model take no scope.
   - **Runtime.** Debug builds, including tests, count the transactions each task holds open. A provider credential resolution, a memory model call or a memory embedding call panics while the count is above zero. A task that opens a second transaction while it holds one gets a warning with a backtrace; #1853 turns that into a failure.
   - **Static.** The `runner-outside-locks` check also rejects a model or embedding call, unless it comes after a `leave`, in a function that takes a transaction, lease, memory scope or semantic session, takes a lock, or uses its scope's lease.
7. **`application_name` names the holder.** A connection's name is its process (`server`, `worker`), unless its URL names one. A transaction opened inside a labelled piece of work appends the label, for example `server/memory:offload_extraction`, `worker/step` or `server/plan_disclosure`, cut to 63 bytes from the process part. A Deployment Scope keeps `deployment:<label>`. The rig and tests run with `log_lock_waits = on` and `deadlock_timeout = 1s`; production settings are unchanged.

## Known exceptions

#1823's first PR moves the memory engine jobs. The paths below still call a provider inside their transaction. They are listed in `PROVIDER_IO_KNOWN_EXCEPTIONS` in `scripts/static_checks.py` and wrapped in `provider_io::known_exception` at runtime. The second PR moves them and empties both lists.

- Run recall, recall at Task start, and the direct recall and reflect API (`aidash-application` `memory.rs`);
- Run semantic search (`semantic/retrieval.rs`);
- Federation source semantic search, which keeps its description lease across the query embedding (`aidash-application` `authorization/source/search.rs`, marked at runtime only because the static check does not see its scope type);
- index embedding (`semantic.rs`, `indexing.rs`);
- the approval auto-judge, whose Decider call runs while the worker step holds its authority transaction. The step suspends that transaction around inference but not around this call (`outages.rs` `Gate::judge`, marked at runtime only because the call reaches the provider through the Decision Gate's ports);
- the Drive personal index, which holds its policy lease for one send on purpose. The second PR decides whether it stays.

## Consequences

- A memory job's model call no longer holds the Thread, Run or Journal rows. Run steps, disclosures and other memory jobs proceed during it.
- Two jobs on one Thread can now overlap their calls. The second publishes against what the first wrote, or retries.
- A job that loses its claim during a call costs no second provider request.
- A job's audit and earlier phases commit before its last phase. A failure after a call keeps what the earlier phases committed; replay makes the next attempt converge.
- `pg_stat_activity` names the work that holds a session.
