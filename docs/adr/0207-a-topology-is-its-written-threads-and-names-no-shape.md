---
status: deprecated
---

# A Topology is its written Threads and names no shape

Decided on 2026-12-11 in a grilling session (#1513). ADR 0175 had the Conductor name a shape (one, chain, star, tree, ring, mesh, board, composed by series, parallel, substitute, loop and overlay) and also write the Threads out. The host expanded the name and refused a document whose Threads differed from the expansion, or whose shape the current stage did not run. ADR 0193 placed a Work Queue only as the value of `parallel` or as a `star` spoke. The owner judged a closed, finite set of shapes an unjust limit on the model: a structure outside them may be the best one for a task, and edits made after a Task's feedback may move a team away from every named shape. Offering shapes as guidance is fine; refusing anything that departs from them is not.

## Decisions

- **The document has no `shape`.** A Topology is its Participants, Threads, Entry and Exit Points, and `load_balancing`. The written Threads are the only structure. The host no longer expands a name or compares an expansion with the Threads, and it refuses no structure for being unlike a shape. A document that still has `shape` is refused as `shape_removed`, with how to rewrite it.
- **Shapes are examples in the conducting guide.** The guide keeps the named structures as common examples and tells the Conductor to depart from them whenever another graph fits the task better.
- **The graph rules stay and run on the written Threads:** form, Entry and Exit Points, reachability, carriers and joins, cycles, people and other Nodes, boards, simple passing, named entities, authority, models, rounds and Work Queues.
- **An intended cycle is declared by a Back Pass.** A Thread's `back` lists pass pairs that close a cycle; each must be one of its pass pairs. Every cycle in the pass graph contains at least one Back Pass, or it is refused as undeclared.
- **A Back Pass is bounded or unbounded, and fixed or break/continue.**
  - With `rounds`, it can be taken at most that many times per piece of work, up to the Tenant's round limit.
  - A fixed Back Pass is taken together with the holder's other pass pairs until its rounds are used up, as ring and loop were.
  - With `control: break_continue`, the holder's Agent chooses on each pass: `continue` goes round again along the Back Pass only, and `break` leaves along the other pass pairs only. Used-up rounds force a break.
  - Without `rounds`, the loop is unbounded, like `while true`, and is always break/continue. A cycle with an unbounded Back Pass must have a way out towards an Exit Point.
  - The Tenant's round limit still stops an unbounded loop as an emergency stop, and the Conductor and the people are told.
- **Other passes do not choose.** An ordinary pass still goes to every enabled pass pair. Only the holder of a break/continue Back Pass chooses, and only between continuing and breaking.
- **A Work Queue is bound to its members.** Each `load_balancing` entry names its member Participants. Its entries, exits and upstream follow from the pass pairs that cross the members' boundary.
- **The Graph View draws Threads as edges.** Participants are nodes. A Thread of two is a line, and a Thread of three or more is a point with a line to each member. Direction, Back Passes and their control are marks on these edges, and a Work Queue is a frame around its members. Drawing a line in the editor creates a Thread or adds a Participant to one. Nothing is drawn per shape any more.

## Considered Options

- **Keep `shape` as an optional label.** Rejected: nothing would check it, so it would drift from the Threads and mislead readers.
- **Drop only the per-stage allowlist and keep the comparison.** Rejected: the comparison is exactly the constraint being removed.
- **Bound every cycle by the Tenant's limit without declaring it.** Rejected: the document would no longer say where work goes round or how often, and the host would have to pick which pass counts a round.
- **One `max_rounds` per Thread.** Rejected: it cannot tell two cycles in one Thread apart.
- **Let every pass choose its targets.** Rejected for now: the Conductor states per loop whether its Agent decides, and branches that are not loops are expressed by how the Threads are drawn.
- **Convert stored documents.** Rejected: Aidash is not deployed, and a converter would keep the expansion alive only for itself.

## Consequences

- ADR 0175 is superseded where it has the document name and expand a shape, compares the expansion with the Threads, refuses structures by stage, attaches a `why` to each shape, and draws a region per shape in the Graph View. Its other decisions stand.
- ADR 0193 is superseded where it binds a Work Queue to a position in a shape. Its scaling and completion rules stand.
- The conducting guide gets a new pinned version; older versions stay readable for Threads already pinned to them, but a document they lead the Conductor to write with `shape` is refused with a message explaining the rewrite.
- Playbooks (#1497, #1502) compare Threads, Back Passes and Work Queue members instead of shapes.
- The validator can no longer rely on the expansion to know which cycles were intended, so it depends on the Conductor declaring Back Passes. An unbounded loop that never breaks runs until the Tenant's limit stops it.
