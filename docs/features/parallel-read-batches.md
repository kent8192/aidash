# Parallel read batches

When one model response contains several independent read calls, Aidash can
run them at the same time as a **Tool Batch**. Batching is opt-in, and every
call outside a batch keeps the sequential path.

## Enabling

Set `AIDASH_TOOL_PARALLELISM` in the environment of each server or worker
process that executes Runs. The default of `1` keeps calls sequential.
Values from `2` through `4` enable batching. To allow up to four concurrent
batched calls, set the variable before starting the process.

```sh
export AIDASH_TOOL_PARALLELISM=4
```

Existing Agents need no changes. The Registry rejects `tool_parallelism`
in an Agent definition. For a new Agent, a minimal `config` with a registered
model looks like this.

```json
{
  "model": { "id": "model", "version": "1.0.0" },
  "instructions": "Research the working files."
}
```

All workers in one process share its slots across Runs. Each replica has
its own slots. A batched call waits for one slot and holds it until its
result is recorded. The server's fixed internal Run ceiling of 64 is above
every supported process setting.

[Step Admission](../operations/database.md#step-admission) counts one
database connection per concurrent call plus one for the Run's authority
lease (ADR 0153). At `4` the Work pool must fit at least five connections
for one step, or startup fails.

In a fleet that still runs workers built before the persisted-state capability
gate, keep `AIDASH_TOOL_PARALLELISM` at 1 until every worker is upgraded
([rollout](../operations/worker-activation.md#persisted-state-capabilities)).

## Eligible calls

A provider must declare a tool concurrency-safe. Read-only effect or replay
safety alone does not make a tool eligible. The initial set:

| Tool          | Resource claim                                    | Output bound                             |
| ------------- | ------------------------------------------------- | ---------------------------------------- |
| `file_read`   | Run file sources, shared                          | `max_bytes`, at most the Node read limit |
| `file_search` | Run file sources, shared                          | Node search byte limit                   |
| `skill_list`  | Pinned Skills, shared                             | Page size × Skill metadata               |
| `skill_load`  | Run file sources and Pinned Skills, **exclusive** | Skill package limits                     |

Run file sources are the files a Run reads by `file_id`: its Reference set,
Thread Attachments and Node Drive files. A `file_read` of a Scratch Space path
or a `file_search` with `scope: "scratch"` waits on the Execution Pod and stays
sequential: the Node's Scratch Space is a shared filesystem that other Tasks
change concurrently ([ADR 0162](../adr/0162-each-node-has-a-shared-scratch-space.md)).
`file_read` with `representation: "model_input"` stays sequential, because
selecting model media changes the next request. `skill_load` updates the Run's
loaded-Skill markers under an exclusive lock on the Run's file sources, so a load never
shares a batch with another load, a list, or a file read or search.

Registry configuration can only lower this declaration. A descriptor, or a Tool
or Bundle Binding, may set `"narrow": {"concurrency": "sequential"}`; other
Binding kinds reject the field. A claim of `shared_read` for a tool whose
provider is Sequential is rejected.

## How a batch forms

The batch starts at the first call that has not run yet. It extends in the
model's order and stops before the first call that:

- was not exposed to the request that produced the response, for an Agent
  with `deferred@1` exposure (an unloaded capability, or one loaded earlier in
  the same response); the sequential path then records its exposure error;
- is not concurrency-safe, or whose resource claims or output bound cannot be
  derived from its arguments;
- conflicts with a claim already in the batch (exclusive access to the same
  resource);
- would exceed the process ceiling, or
- could not fit the request budget if every earlier call in the batch returned
  its estimated worst-case result.

Calls are never reordered: a write between two reads ends the batch. A batch
needs at least two calls; otherwise the call runs alone. Batches form only in
ordinary execution. They never form during run-message catch-up, while
selected model media is pending, or before required message reads are done.

The budget check only decides whether calls run together. Each call's content
bound, plus a fixed 2 KiB result envelope, is measured as if every byte were a
control character escaped in the request encoding. File metadata, such as a
long Skill origin, can exceed that envelope. Adopted results are charged at
their actual size, exactly as when the same calls run one at a time, and the
next request is compacted to fit as usual. With default Node limits,
large-window models batch reads, and small windows mostly fall back to
sequential calls.

## Durability and recovery

- Admission is one transaction. It records the batch range in the Run and
  journals every call as started, before any call executes, and only after it
  confirms the worker lease and that no newer Run input exists. Each call keeps
  its original key, `{run}:{response epoch}:{index}`.
- Each call records its result when it finishes. After every call has finished,
  the results are added to the Context Journal in call order, even when calls
  finished out of order.
- After a restart, completed results are reused and unfinished calls run again.
  Every eligible tool is read-only and replay-safe, so the uncertain-effect
  path cannot occur.
- Current authority is checked for every call before admission. All calls of a
  batch run under the Run's single authority lease, so a revocation waits until
  the batch ends. A batch resumed after a restart rechecks authority, and a
  revoked call records its denial instead of running.
- Cancelling the Run during a batch drops calls still in flight, and none of the
  batch's results are adopted. Losing the worker lease stops the step, as it
  does for a sequential call.
- An error in one call does not stop the others. After all calls finish, the
  first failure in call order fails the step, and recovery reuses the results
  that completed.

## Read receipts

Each batched `file_read` and `file_search` result carries the revision of the
file source it actually read, where the source has one. Scratch Space files
have no revision: they are read live. Calls in one batch can observe different
revisions, and a batch never claims a consistent snapshot across calls or
external services.
