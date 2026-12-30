# A Tool Batch runs under one Run authority lease

Amended by ADR 0153 (2026-11-28): a step's batched calls are counted when the step is admitted against the Work pool; startup only checks that one step fits the pool.

Decided on 2026-10-09 (#119). Every call of a Tool Batch runs under the Run's single outer authority lease. That lease is the authorization transaction that holds its shared row locks for the whole step. Each call opens its own inner transaction from that lease. Authority checks and admission for every call finish before any call is dispatched. A revocation therefore waits until the slowest call in the batch has finished. The outer scope is a read/write lock. Only core tool dispatch takes the read side; every other user takes the write side.

## Considered Options

- Give each call its own authority scope and re-inherit grants per call, so a revocation can land between calls. Rejected: a call admitted under the old grant could still finish and have its result adopted after the revocation committed. Preventing that needs a recheck at adoption plus rules for discarding or keeping completed reads. Holding one lease removes the case entirely, as it already does for a single sequential call.
- Keep the outer scope behind an exclusive lock and serialize dispatch. Rejected: calls would never overlap, which defeats the batch.

## Consequences

- How long a revocation waits now depends on the slowest call in the batch, not on one call. That wait is bounded by existing tool timeouts and by the Run and process Tool Parallelism ceilings.
- Each concurrent call holds one data connection for its inner transaction. Step Admission counts them for each step before it starts (ADR 0153), and startup rejects a ceiling at which one step does not fit the pool.
- Batched calls must not need the outer scope exclusively while they execute. Only operations whose execution uses an inner transaction can declare Concurrency safety. `memory_recall` borrows the outer scope mutably, so it stays Sequential until that changes.
- Since 2026-11-07, a revocation that cannot finish within a limit is refused instead of waiting on, and new work waits behind one that is waiting ([ADR 0121](0121-an-authority-change-raises-a-flag-and-new-work-checks-it-at-its-entrance.md)). Nothing admitted under the old rules runs on after a change has returned.

## Amendment on 2026-12-16 for withdrawal

The [Authority Change amendment](0121-an-authority-change-raises-a-flag-and-new-work-checks-it-at-its-entrance.md) defines the narrow exception
for private calculations and the conditions for replacing a long lease.
They qualify the original lifetime guarantee above. Keep the shared
lease wherever withdrawal cannot be enforced and confirmed. Admission,
connection accounting and ordered adoption still cover the entire batch.

## Amendment on 2026-12-24 for steps without tool calls

Only a step that calls tools, or takes up a call that waited for its operation, holds the lease. Every other step, the one that ends the Run with an answer included, commits its admission and proves the Run's authority again in each short transaction ([ADR 0234](0234-enforce-transaction-boundaries-and-task-isolation-at-compile-time.md)).

Most calls run to their end under the lease, so a withdrawal waits for them. A call that first has to read stored bytes, embed a query or have a Pod placed gives the lease up for that work and proves the authority again when it takes the lease back. This was already so before this amendment. The other calls of its batch wait until the lease is back. A withdrawal can land during that work. The call is then refused, the Run pauses, and nothing of the call is adopted.

A call that is itself a request to a service or the Runner gives the transaction lease up as well, once it is admitted: a registered HTTP or MCP tool, `http_get`, page reading, an Agent Browser tool, a tool of a plugin's stdio server, a Journal Query, `web_request`, a Runner file write or copy, and remote Home delegation or file delivery. No database transaction stays open around the external call ([ADR 0224](0224-the-server-never-calls-a-model-or-embedding-provider-while-a-database-transaction-is-open.md)). Before releasing the transaction lease, the worker atomically checks the Tenant's Authority Change flag ([ADR 0121](0121-an-authority-change-raises-a-flag-and-new-work-checks-it-at-its-entrance.md)) and takes a shared session-level advisory lock on a dedicated idle sentinel connection. If an Authority Change is already raised, the unsent call freezes behind it, yields the lease, and rechecks authority before sending. Once the call is in flight, an Authority Change waits on that shared lock up to its wait limit, then refuses with `Policy Busy` and changes nothing if the call has not finished. When the call returns, the worker retakes its transaction lease before releasing the session lock so the Authority Change stays serialized until the step finishes. Runner file writes and copies in a Subnode Thread take a companion shared Subnode session lock so Subnode dissolution and cancellation wait for the write and its settlement before ending the Subnode ([ADR 0110](deprecated/0110-agents-create-subnodes-which-are-run-scoped-groups-not-nodes.md)). A round with a plugin's remote MCP server still runs under the lease lent to its task.
