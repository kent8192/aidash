---
status: accepted
---

# Check conducted read dependencies before handoff

Amended by ADR 0221 (2026-12-15, #1733): handoff dependencies are the Conductor Run's Run Inputs and reads, checked with the same walker under each recipient's authority.

Amended by [ADR 0260](deprecated/0260-applied-topology-carries-confirmed-plan-inputs-and-queued-revocations-hold.md) (2026-12-22, #2116): queued Entry Points pass the same pre-handoff and per-dispatch checks, and deferred revocations place the Work Queue in Authority Hold.

For [#1331](https://github.com/kent8192/aidash/issues/1331), the Conductor starts Agent discovery on its current Node and explicitly names another Node when it needs candidates there. This keeps ordinary local selection compatible with workers that cannot discover Agents on sibling Nodes.

Free-form handoff instructions carry the Read dependencies of the Conductor Run that authored them, including a record of each Agent the Conductor discovered on another Node of the Tenant. Before dispatch to a group of local Entry Points, the host checks those dependencies under each recipient's authority, whether or not the recipient's Run has started. The local group starts together after every check passes. A refused or unconfirmed read blocks dispatch to the group and names the affected Participant and the kind of dependency to the extent the Conductor may see them, for example a federated read dependency. The Conductor can revise the Topology before trying again. Changes to access follow the existing authorization process.

A recipient that may repeat the Conductor's sibling-Node discovery is unaffected, and its Shell and other operations run normally. A recipient that may not repeat it never receives the work, so the Read Recheck is not the first place the incompatibility appears. The worker's Read Recheck continues at its existing boundaries after a successful handoff, and it still refuses a Run whose inherited provenance it may no longer reproduce.

## Amendment 2026-12-11 (#1449)

### Built-in Memory a producer recalled

Handoff dependencies include the sources of the Built-in Memory facts that a Run the Conductor read from had recalled. A Run's output retains those source restrictions.

The recipient must be able to read each source. A Context Journal range carries its Run's reads, a fact learned from another fact carries that fact's sources, and a Drive file follows access to the file. The Agent, Tenant sharing scope, and Duty govern recall. A fact with no recorded source follows the Thread of its bank. A participant bank without a Thread cannot supply that authority. One traversal bound covers all of a Run's facts, and exceeding it refuses.

The refusal names the member Run that recalled the Built-in Memory fact. It identifies a source Thread the Conductor may read and calls a hidden one "another Thread". Because the recalled fact is fixed in that Run's record, the error also says that this recipient can never be handed work in this Run and that the Conductor should choose another recipient or finish and report.
