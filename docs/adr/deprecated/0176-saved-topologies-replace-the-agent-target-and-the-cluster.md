---
status: deprecated
---

# Saved Topologies replace the Agent target and the Cluster

Decided on 2026-12-01 and 2026-12-02 in the topology grilling (#1271, decisions 12, 18, 30, 31 and 34 to 37). ADR 0173 makes every request a Thread with a Conductor, and ADR 0175 makes every team a Topology document. Three things still name an Agent directly: a Thread started with an Agent target, a Duty, and the Tenant Configurator. A Cluster, a Registry definition that names a coordinating Agent, is no longer a Thread target and remains only as a Registry kind. Work for another Node is a Remote Grant for one Agent version, and it cannot be given from inside a Subnode (ADR 0110).

## Decisions

- **A Topology can be saved in the Registry and reused.** A person approves it before it can be used. Its reasons say what kind of request it suits, which is how it is found. A person picks one when starting a Thread, the Conductor picks one among those approved, and the Graph View saves the Topology of a running Thread as a draft.
- **A Thread that starts with a saved Topology skips only the design.** The Conductor still asks when the request is unclear and still writes the Goal. Once the Goal stands, the host hands the request and the Goal to every Entry Point.
- **A Duty registers a Topology.** (Amended by ADR 0263: a Duty may name the Conductor instead, which then designs the team for each Task.) Each Task it starts opens a Thread with that Topology (ADR 0173). The Goal comes from the Duty's procedure, the event goes to every Entry Point, and no Conductor model call is made at the start: the Conductor wakes for the result, a failure, a Topology Request or a person. A Duty without a Topology runs one Agent. What its Router delivers to running work goes to that Thread's Conductor.
- **The Tenant Configurator's Thread starts with a fixed Topology of that one Agent,** from a button on the settings screen. ADR 0151 is otherwise unchanged.
- **The Agent target and the Cluster are removed.** Once Duties, the Tenant Configurator and the tests that start a Thread with an Agent have moved to a saved Topology, a Thread can no longer be started with an Agent, and the Registry's Cluster kind and its Coordinator go. Every top-level Thread then has a Conductor, and the direct Threads of ADR 0173 are gone.
- **A Topology names another Node, not an Agent in it.** That Node's own Conductor takes the work and may build a team there. Its seat sits only in two-party Threads, may be asked, and may be passed work only as an Exit Point, because the other Node has no way to hand work back into the Subnode.
- **On the receiving Node the work is a Thread and a marked Card.** Its Conductor asks whoever handed it the work, never a person of its own Node, and keeps the Goal it was given. It judges its own part; the asking Conductor judges the whole. People of the asking Node cannot read inside the receiving Card.
- **Authority and cost stay where they are today.** The receiving Node decides whether to accept, which tools apply and whether a team may be built, and its Tenant pays for the team and for its Conductor. The asking side needs that Node's consent and the requester's approval.
- **Work may go on to a further Node, never back to one it has passed through.**

## Considered Options

- **Keep the Agent target for people who know which Agent they want.** Rejected: a saved one-Agent Topology says the same and goes through the same checks.
- **Keep Duties on one long Thread.** Rejected with ADR 0173: a Thread's life is its Root Task's, with no exception.
- **Have the Conductor design a Duty's team each time.** Rejected: the same work every morning would pay for the same design every morning.
- **Name an Agent on the other Node, run alone.** Rejected: the receiving Node knows its Agents; the asking Node does not. Saying which Agent is wanted belongs in the role text.
- **Show arriving work as a list for administrators instead of Cards.** Rejected once the receiving side has a Conductor: the work is an ordinary Thread there.

## Consequences

- This is stage 3 of #1271. Until then the Agent target, a Duty's single Thread and the way the Tenant Configurator starts stay as they are, so that the 91 server test files that start a Thread with an Agent keep running unchanged while the new path is built beside them.
- A Remote Grant names "one agent version on another Node" in the glossary; here the asking side names only the Node. PR #1160 forbids a Remote Grant from starting a Built-in agent; the receiving Conductor must be startable by one.
- ADR 0139 keys consent to a team on a receiving Node on the `subnode_*` tools, which ADR 0175 replaces.
- Whether a chain of Remote Grants across Nodes is checked for a cycle today was not verified.
