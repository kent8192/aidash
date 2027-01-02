---
status: deprecated
---

# A team is a Topology document that the host validates whole

Amended by ADR 0207 (2026-12-11): the document names no shape. The host neither expands nor compares a shape, refuses nothing by stage, and the Graph View draws no region per shape; intended cycles are declared by Back Passes on the Threads.

[ADR 0216](../0216-return-held-work-before-failing-a-team.md) amends how the host handles a Participant that ends while holding work.

[ADR 0240](0240-conductor-requests-typed-continuations-and-wait-permits.md) amends Topology Requests to give them a Card-scoped open/resolved lifecycle with mandatory ADR 0218 resolution effects for Participant senders, explicit `resolves` linkage separate from human approval evidence (`request`), a dedicated `request_reply` decline/answer path, and a separate Conductor Question (`conductor_ask`) for non-structural clarifications.

Decided on 2026-12-01 and 2026-12-02 in the topology grilling (#1271, decisions 20 to 33 and 44 to 58). ADR 0110 gave a Subnode a leader, members and an allowance, and one way for work to move: the leader's Run takes every Task, and members may write to the creator. Agents could work side by side but not with each other. A chain, a critique or a shared board could be imitated only by a coordinating model that relayed everything. Building a team took several calls, and each refusal named one fault: seven attempts on 2026-11-06 and nine in a rehearsal on 2026-11-21 before a team stood.

## Decisions

- **A Subnode's structure is its Topology, written as one JSON document.** The Conductor (ADR 0174) writes it and is the only one who changes it. A Root Task has at most one Subnode, and the Conductor stands outside it.
- **A Subnode has no leader. It has Entry Points and Exit Points.** Work enters at every Entry Point at the same moment, and only an Exit Point returns work to the Conductor. A structure may have several of each.
- **Every link is a Thread with Participants.** Two Participants share a line; three or more share a board. A Thread states who may write in it. A Participant is an approved Agent version, an Agent written under a Generation policy of the Node, a person, or another Node.
- **Two things travel on a Thread: work and notes.** Work comes with a promise of a result; a note does not. Work is handed over in one of two ways. To **ask** is to get the result back. To **pass** is to be done with it: the receiver carries it on until an Exit Point returns it.
- **Passed work keeps its return address.** One return answers every piece a Participant holds. A Participant with several pass targets gives each a copy at once, and the Conductor counts a hand-over as back when every copy has returned. A Participant that several others pass to is woken when every piece that can still reach it without a back pair has arrived. The rounds of a ring or loop are an upper bound, counted per piece of work: a pass hands the remaining rounds on, and an ask starts a new piece with rounds of its own.
- **A board says whom a message wakes:** the Participants it names (the default), everyone (allowed with at most 8 participants), or a moderator who names who goes next.
- **The document names its shape and also writes it out.** The shapes are one, chain, star, tree, ring, mesh and board. They compose by series, parallel, substitute, loop and overlay. The host expands the name and compares it with the written Threads, Entry Points and Exit Points as sets. Because Participants are named, no shape has to be recognised.
- **The host validates the whole document and returns every fault at once.** Twelve rules. Nine depend on the document alone: its form; Entry and Exit Points exist; everyone is reached; passed work cannot get stuck; cycles are declared and counted; the structure matches the name; people and other Nodes are used as they can be; boards; passing stays simple. Three depend on the Node's state: who is named exists and is approved; tools and Secrets are within the requester's authority; every Agent has an approved model. No model takes part in the check. The document is at most 256 KiB.
- **A structure the host cannot run yet is refused by name.** The validator takes what the host supports as a value. Stage 1 of #1271 runs `one`; stage 2 adds star and chain; stage 3 the rest.
- **The document says why.** Each shape and composition, each Participant, each Thread, and the Entry and Exit Points together carry a `why` of 1 to 500 characters, in free text; "standard" is enough where the shape gives the answer. The host checks that a reason is there and never what it says.
- **A Topology Request asks the Conductor for a change.** A Participant sends one from inside the Subnode; a person sends one from the Graph View. Both say why. An update replaces the whole document and names the revision it started from, a Participant that still has work cannot be removed, and added tools, Secrets or other Nodes go to the requester's approval. What changed carries a new reason and the request behind it.
- **The Graph View is the picture of one Thread's Topology.** It opens inside a Card and draws the Conductor, the Participants, the Threads between them, the direction of ask and pass, Entry and Exit Points and a region per shape, with live state on top and a replay from the Thread's start. Its editor changes nothing: what a person draws is sent to the Conductor as a Topology Request with a reason, and the Conductor writes, checks and applies the document or says why not.

## Considered Options

- **A tool per shape** (`subnode_create_star` and so on). Rejected: one document carries any composition, and its reasons, in one call.
- **Let the host build the structure from the name.** Rejected: writing both lets the host catch a Conductor that named one shape and meant another.
- **Links as pairwise edges, recorded in a Thread.** Rejected: a board for three or more would need a second mechanism, and "every exchange is in a Thread" would not hold.
- **Results always return to whoever handed the work over.** Rejected: a chain's result would have to travel back through every stage. Hence pass beside ask.
- **Wake every participant of a board on every message.** Rejected as the default: on 2026-11-06, 89 of 93 messages were sent by Agents.
- **Nested Subnodes with their own creators.** Rejected: composition inside one document gives the same structures with one author and one cap.
- **A proof assistant in the check, or soundness of workflow nets.** Rejected for now: the rules are reachability, cycle checks and a comparison of sets. A small simulation of how work flows is run beside them in the tests. It showed that composing valid parts can give an invalid whole, which the validator refuses because it checks the expanded result, and it found stalls the first rules missed (see Consequences).
- **Structured reasons, with the questions of the conducting guide by number.** Rejected by the owner in favour of free text.

## Consequences

- ADR 0110 is amended: no leader, no allowance separate from the document, no Subnode created by a member, and the cap is the requester's authority (ADR 0174). `subnode_create`, `subnode_task`, `subnode_message` and the member tools give way to the Topology tools, a hand-over to Entry Points, and Topology Requests. ADR 0139 keys a receiving Node's consent to a team on the `subnode_*` tools and has to name the new ones.
- The former Graph View's five Node-wide modes, its neighbourhood focus and its expansion into other Nodes are removed. The lanes that show who was awake when stay, for the Participants of the Thread. The per-Agent relationship graph is untouched.
- In a run on 2026-11-28 and 29 two executions of the same Agent waited for each other (#1191, #1240). A migration named `0197_unorder_runs` has since landed and whether they still wait was not checked. Until it is, a structure that relies on copies of one Agent running at once may be slower than it looks.
- A message is a read for whoever receives it (#793). The more Threads a structure has, the further one withdrawn read reaches.
- Asked work can be passed on, so an asker and a join can wait on each other. The validator refuses a structure in which an ask's answer depends on a join that waits for the asker's own piece, asked work can be passed back to its asker, or a back pair lets an outstanding ask be made again. On every wiring of four Participants and of five with at most two ask pairs the validator and the simulation agree, and no random composition the validator accepted stalled. It refuses some structures that would run.
- The host that counts rounds and wakes joins while a team runs is not built yet; the simulation in the tests is the only thing that plays these rules today.
