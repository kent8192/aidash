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

The limit applies across all Runs in the process. Each replica has its
own limit. A batched call holds one place until its result is recorded.
The limit controls concurrent calls within a response. [Worker Slots](shared-tasks.md#worker-capacity)
control how many Run steps can execute.

[Step admission](../operations/database.md) counts one database connection
per concurrent call plus one for the Run's authority lease. At `4` the
Work pool must fit at least five connections for one step.

## Eligible calls

Aidash requires an explicit concurrency guarantee from the tool provider
and checks the actual contract. A `readOnlyHint` alone is insufficient.
The resource claims below apply only within a batch. They do not grant a
[Work Claim](shared-tasks.md#work-claims) on the Task.

| Tool          | Resource claim                                    | Output bound                             |
| ------------- | ------------------------------------------------- | ---------------------------------------- |
| `file_read`   | Run file sources, shared                          | `max_bytes`, at most the file read limit |
| `file_search` | Run file sources, shared                          | Search byte limit                        |
| `skill_list`  | Pinned Skills, shared                             | Page size × Skill metadata               |
| `skill_load`  | Run file sources and Pinned Skills, **exclusive** | Skill package limits                     |

Run file sources include reference documents, Message attachments, and
Workspace files. A `file_read` of a [Scratch Space](scratch-spaces.md)
path or a `file_search` with `scope: "scratch"` uses the Run's private
execution environment and stays sequential.
`file_read` with `representation: "model_input"` stays sequential, because
selecting model media changes the next request. `skill_load` updates the Run's
loaded-Skill markers under an exclusive lock on the Run's file sources, so a load never
shares a batch with another load, a list, or a file read or search.

Registry configuration can only lower this declaration. A descriptor, or a Tool
or Bundle Binding, may set `"narrow": {"concurrency": "sequential"}`. Other
Binding kinds reject the field. A claim of `shared_read` for a tool whose
provider is Sequential is rejected.

## How a batch forms

Aidash considers calls in model order. It stops adding calls at the
first of these conditions.

- The model requested a capability outside the original request's exposure
  set. With `deferred@1`, loading a tool in the same response cannot make
  it eligible. The sequential call records the exposure error.
- The tool cannot run concurrently, or its arguments do not establish a
  resource claim and an output bound.
- An existing call needs exclusive access to the same resource.
- Another call would exceed the process limit.
- The worst-case results of the combined calls exceed the request budget.

A write between two reads ends the batch. A single eligible call runs
alone. Batches wait until the Run has processed required Messages and
pending model media.

The budget check only decides whether calls run together. Each call's content
bound, plus a fixed 2 KiB result envelope, is measured as if every byte were a
control character escaped in the request encoding. File metadata, such as a
long Skill origin, can exceed that envelope. Adopted results are charged at
their actual size, exactly as when the same calls run one at a time, and the
next request is compacted to fit as usual. With the default limits,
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
- Aidash checks access before admission, on resumption, and before adopting
  a result. Revocation takes effect immediately. A resumed call without
  access records its denial.
- Cancelling the Run during a batch drops calls still in flight, and none of the
  batch's results are adopted. Losing the worker lease stops the step, as it
  does for a sequential call.
- An error in one call does not stop the others. After all calls finish, the
  first failure in call order fails the step, and recovery reuses the results
  that completed.

## Read receipts

Each batched `file_read` and `file_search` result carries the revision of the
file source it actually read, where the source has one. Scratch Space files
are read live and have no revision. Calls in one batch can observe different
revisions, and a batch never claims a consistent snapshot across calls or
external services.
