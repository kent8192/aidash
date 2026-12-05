---
status: proposed
---

# Check conducted read dependencies before handoff

For [#1331](https://github.com/kent8192/aidash/issues/1331), the Conductor starts Agent discovery on its current Node and explicitly names another Node when it needs candidates there. This keeps ordinary local selection compatible with workers that cannot discover Agents on sibling Nodes.

Free-form handoff instructions carry the Read dependencies of the Conductor Run that authored them. Before dispatch to a group of local Entry Points, the host checks those dependencies under each recipient's authority. The local group starts together after every check passes. A refused or unconfirmed read blocks dispatch to the group and identifies the affected Participant and dependency to the extent the Conductor may see them. The Conductor can revise the Topology before trying again. Changes to access follow the existing authorization process. The worker's Read Recheck continues at its existing boundaries after a successful handoff.
