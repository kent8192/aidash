---
status: deprecated
---

# A Conductor settles, designs and judges every request, and never does the work

Decided on 2026-12-01 and 2026-12-02 in the topology grilling (#1271, decisions 13 to 20 and 28). A person had to choose an Agent before saying what they wanted, so they had to know which Agent fitted. The Agent they chose then both split the work and did part of it. In a run on 2026-11-28 and 29 a coordinating Agent that only dealt work out and waited used 7.7 M input tokens against 10.8 M for its three workers, most of it in a wait loop (#1191, #1185). A team could use only what its creating Run could (ADR 0110), so an Agent that organised others needed every tool they needed.

## Decisions

- **Each top-level Thread has one Conductor.** It is a Built-in agent of every Node, as the Tenant Configurator is (ADR 0151). A person starts a Thread from a request alone and no longer chooses an Agent. The Conductor's model is chosen when the Thread starts; a Tenant Administrator sets the default, and with none set and none chosen the start is refused.
- **The Conductor never does the work.** It answers in words and reads what the requester may read: files, references, the Threads named with `@`, and the list of Agents. It writes nothing and runs nothing. A request that needs only words gets an answer and no team; any work, however small, goes to a team of at least one Agent. A Root Task therefore has no Subnode or one.
- **It settles the request first.** When the request is unclear it asks the requester in the Thread. It then writes the Goal (ADR 0161), and the requester accepts it. Planning ends when the Goal stands.
- **It designs the team and is the only one who changes it.** It writes the Topology document (ADR 0175) and hands the work to every Entry Point at the same moment. Participants and people ask it for changes with a Topology Request.
- **It sleeps while the team works.** It is woken only when every piece of work it handed over has come back from an Exit Point, when something failed, when a Topology Request arrives, or when a person writes. Between the hand-over and its return it makes no model call.
- **Completion is judged twice.** The Conductor judges what came back against the Goal and gives the final answer. The separate judge of ADR 0161 then judges that answer. The Conductor is lenient towards a team it designed, and a Task that could not be done has been recorded as completed before (#1190).
- **A team may use what the requester may use.** The cap of ADR 0110, "what the creating Run may use", becomes "what the person who made the request may use on this Node". The Conductor itself holds no working tools. A Topology that hands out a tool, a Secret or a seat for another Node goes to the requester's approval.
- **The requester stays the requester.** A Thread may hold several people, and any of them may write. Authority, approvals and Budgets stay with the person who made the request, as the first brake of ADR 0143 says.
- **The Conductor's prompt is the conducting guide.** A one-line instruction on the Agent definition and a guide bound to it as a Skill, in the form of the Tenant Configurator. The guide holds the questions that decide a structure, the structures with the work each suits, and the form of the Topology document. Its three advisory numbers (a mesh above four members is discouraged, a ring starts with two rounds, an environment failure is retried once) are advice to the model, not limits the host enforces.
- **With a saved Topology the Conductor still settles the request.** It asks and writes the Goal, and only the design step is skipped (ADR 0176).

## Considered Options

- **A person chooses the Agent, as before.** Rejected as the only way in: it asks the person to know the answer to the question the Conductor exists to answer.
- **A default Agent per Node, registered by an administrator.** Rejected: its team would be capped by that Agent's tools, so the default Agent would have to hold everything.
- **A host-side router that picks an Agent in one model call without tools.** Rejected: it cannot ask the person, write a Goal or judge the result.
- **Let the Conductor do small work itself.** Rejected: one role, and no need for it to hold tools.
- **One judgment, by the Conductor alone.** Rejected for the reason given under "Completion is judged twice".
- **Wake the Conductor when every Exit Point has returned.** Rejected: in a structure with two Exit Points one may never be handed work, and the Conductor would never wake. The rule counts the work handed over, which is known from the start.

## Consequences

- #1219 and #1221 said that no orchestrating model may be mandatory. A Conductor on every request is one. This ADR is the later decision and stands; a request that one Agent can do costs one Conductor pass and a one-Agent team.
- Starting a Thread no longer takes an Agent on the path that people use. The Agent target stays for Duties, the Tenant Configurator and existing tests until ADR 0176 replaces it.
- A Built-in agent could not be started by a Remote Grant (PR #1160). The Conductor of a receiving Node must be (ADR 0176).
- A withdrawn read of a message the Conductor received stops the Conductor's execution (#793). It is the only one its Thread has, so such a stop halts the whole request.
- Which structure the Conductor chooses, and whether its choices are good, is measured at each stage of #1271 against the build of 2026-11-21 (3 h 18 min, about 8.1 credits, 124 of 124 checks).
