# Lock inventory for #2016

[ADR 0231](adr/0231-database-locks-follow-a-typed-repository-wide-hierarchy.md)
defines the contract. The [registry](../server/src/database/lock_order/resources.rs)
is the linear extension of the target wait graph. Every blocking edge increases
the explicit numeric rank, or the row ID within one rank. Equal keys require
an already sufficient mode. An advisory name starts with `@` and includes
its key family. The declaration order and the spelling of a name carry no
ordering semantics.

## Extraction

Run `python3 scripts/static_checks.py lock-order`. The counted
[baseline](../scripts/lock_order_baseline.txt) records file, enclosing function
and acquisition expression in source order, including tests. For line numbers
run the following from the repository root.

```sh
python3 - <<'PY'
from scripts.static_checks import ROOT, lock_sites
for site, line in lock_sites(ROOT):
    print(line, site)
PY
```

For the stack base at `2b84998972`, group these sites by function, pair earlier
and later targets, then check the caller's transaction lifetime, branches and
wait policy. Resolve Query targets through `from`, ORM model table names and
the gateway definitions in execution migrations 0285, 0290 and 0305 and
registry 0125. The gateway and direct Query branches of one call are alternatives.
The 33 gateway definitions include a two-table requester join and a three-key
event guard. Dynamic purge queries expand over the schema inventory.

The scan is lexical. It cannot prove call-graph coverage or infer the table
behind arbitrary dynamically generated SQL. Source order across branches is
only a candidate edge. For example, `paid/admission.rs::required` applies
NOWAIT to queries built in `fence`. Do not add blocking edges from that
textual sequence. The baseline records existing acquisitions, including
inversions. Remove entries when migrating each repository.

## Reviewed paths and decisions

| Source under server/src/apps                                                           | Observed order or conflict                                                                             | Target order and migration                                                                                                                                                                                         |
| -------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| identity/services/node_purge.rs, identity/repositories/nodes.rs                        | Policy snapshot, nodes advisory key, deletion hold                                                     | Keep policy before the nodes key. Tenant and Node rows precede deletion holds. Preserve exclusion against Restore.                                                                                                 |
| identity/services/node_purge/rows.rs and copy/stage.rs                                 | Units, semantic entries, tasks, then dynamic table iteration                                           | Discover the row set and take locks by rank and ID before FK-ordered deletion. Include dynamically selected tables.                                                                                                |
| identity/models/authority.rs, workspaces/repositories/scratch.rs                       | Credential before dashboard mapping, remote admission before credential                                | Keep credential before mapping. Acquire authority before dependent admission or retry after discovery.                                                                                                             |
| execution/repositories/settle.rs                                                       | Card head UPSERT, request claim, business rows                                                         | Discover under the head. Lock Thread, Task, Run, Subnode, then revalidate the selected request. Apply to all four queues.                                                                                          |
| identity/repositories/subnodes.rs and execution/repositories/subnodes.rs               | Creator Run before Subnode, reverse control paths use NOWAIT                                           | Preserve Run before Subnode. Use the nonwaiting helper for late discoveries.                                                                                                                                       |
| workspaces/repositories/duties.rs                                                      | Takeover updates authorization after Duty work                                                         | Lock authorization_threads before duties to align with authorization readers.                                                                                                                                      |
| knowledge/repositories/engine_jobs.rs and memory_scope.rs                              | Read takes Thread before bank. Write checks the claim before settings. Stamp reads bank before policy. | Policy, Thread, settings, bank, then job. Move claim locking after validation inputs.                                                                                                                              |
| knowledge/services/remote_memory.rs, repositories/bindings.rs and sharing/requester.rs | Binding and task participant precede participant. Later Thread lookups can reverse the reader order.   | Discover Threads first, then authorization, bank, bindings and participants. Revalidate after locking.                                                                                                             |
| knowledge/repositories/native_memory.rs and remote_memory_reads.rs                     | Receipt and remote gates precede Units. Mutation bumps bank after Unit writes.                         | Hold bank at sufficient strength before receipts, gates and Units. Treat bump_bank as a write lock.                                                                                                                |
| identity/services/peer/semantic.rs and knowledge semantic writers                      | Remote operation before grant, late index and Thread checks                                            | Acquire grants first. Thread and index precede entries and dependent writes.                                                                                                                                       |
| drives/repository.rs::memory_file                                                      | Selected version, entry, then possibly another origin version                                          | Discover both versions, acquire sorted versions before entries and recheck.                                                                                                                                        |
| execution/repositories/task_pods and placement/candidates.rs                           | Placement probes older Runs and operations                                                             | Reserve one Tenant and Scratch Space key after either candidate type. Under admission, inspect committed older work without waiting on candidates.                                                                 |
| execution/models/run_inbox_heads.rs and event_records/publication.rs                   | Inbox UPSERT precedes commit-time sequence acquisition                                                 | Keep the inbox and sequence last. The event FK guard checks tenants, node_names and threads with KEY SHARE NOWAIT. The atomic_gate trigger uses SHARE NOWAIT separately from the blocking coordinator acquisition. |
