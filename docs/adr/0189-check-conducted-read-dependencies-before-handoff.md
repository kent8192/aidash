---
status: accepted
---

# Check conducted read dependencies before handoff

For [#1331](https://github.com/kent8192/aidash/issues/1331), the Conductor starts Agent discovery on its current Node and explicitly names another Node when it needs candidates there. This keeps ordinary local selection compatible with workers that cannot discover Agents on sibling Nodes.

Free-form handoff instructions carry the Read dependencies of the Conductor Run that authored them, including a record of each Agent the Conductor discovered on another Node of the Tenant. Before dispatch to a group of local Entry Points, the host checks those dependencies under each recipient's authority, whether or not the recipient's Run has started. The local group starts together after every check passes. A refused or unconfirmed read blocks dispatch to the group and names the affected Participant and the kind of dependency to the extent the Conductor may see them, for example a federated read dependency. The Conductor can revise the Topology before trying again. Changes to access follow the existing authorization process.

A recipient that may repeat the Conductor's sibling-Node discovery is unaffected, and its Shell and other operations run normally. A recipient that may not repeat it never receives the work, so the Read Recheck is not the first place the incompatibility appears. The worker's Read Recheck continues at its existing boundaries after a successful handoff, and it still refuses a Run whose inherited provenance it may no longer reproduce.
