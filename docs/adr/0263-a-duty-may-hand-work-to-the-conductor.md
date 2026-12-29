---
status: deprecated
---

# A Duty may hand work to the Conductor

Decided on 2026-12-13 and 2026-12-23 in the grillings of #1659 (decisions 1 to 4, 9, 15, 16 and 20). A Duty names an Agent or a Playbook, and both fix the team before the work is known. A Duty that watches something meets cases nobody has described: the invoice is missing for a new reason, the check fails in an unfamiliar way. The Conductor can choose a team for such a case, but until now only a person's request reached it, with a person approving its Goal.

## Decisions

- **The Conductor is a third target of a Duty.** The Duty gives it a Goal as fixed text, and the Conductor chooses the team. Its Router can hand over one piece of work the same way, whatever target the Duty names. Exactly one target is named.
- **Nobody approves the start.** The Requester approved it when they set the Duty up with its Goal. What the team does is still decided by the Requester's authority, Approval Mode and Approval Rules.
- **The cost goes to the Duty's Budget, with no cap per investigation.** The Budget is the brake (ADR 0143).
- **The result comes back to the Duty as an event.** Only a Router acts on it. The event continues the chain of causes, so a Duty that keeps starting work from its own results stops at the limit of ADR 0214.
- **A Router may give work a key.** While work under that key is open, an event with the same key goes to it, and no second Thread opens. An event equal to the last one that work received is recorded and wakes nobody, so watching an unchanged mismatch costs no model call. The key is free again only after the Router has read how the work ended, so a Router that counts tries never misses one.
- **The scripts of a Duty for the Conductor run in Script Runner,** because the Duty has no Agent to run them.
- **The core does not know the condition.** It neither checks that a condition holds nor counts tries. A Tenant composes that from a Watcher, a Script tool, a Collection, the Router key and a Delayed Event, and a built-in Skill teaches it, including the stop after three tries.
- **An app or a Script tool does not call the Conductor.** It sends an event and a Duty hands the work over, so the work has the authority and the Budget of the Duty's Requester.

## Considered Options

- **A new tool with which a Task's Agent hands an exception to the Conductor in a second Thread.** Rejected: every Task of a Duty already runs in a Thread with a Conductor, and `topology_request` asks it to change the team.
- **A controller, a case or a condition object in the core.** Rejected: only the Tenant can say what the condition is, and the existing parts compose it.
- **A cap on the cost of each investigation, or a limit of three tries per key in the core.** Rejected: the first repeats the Budget, and the second needs to know whether the condition holds.
- **Wake the Conductor for every observation.** Rejected: each check would cost a model call while nothing changed.
- **Compare a digest the Router gives instead of the payload.** Rejected: two ways to say "the same" can disagree. A sender leaves out of the event what does not matter.
- **Start the Duty's own work for a result when there is no Router.** Rejected: that work would report again, without end.
- **Give the Conductor the Goal without a person's approval in every Thread.** Rejected: in a Thread a person asks once and can be asked back. Only a Duty is set up in advance.

## Consequences

- This amends ADR 0176, where a Duty starts without a Conductor model call, and ADR 0205, where a Duty always runs its Playbook as written. Both stay true for a Duty that names an Agent or a Playbook.
- A Duty for the Conductor pays for a design each time. A known procedure belongs in an Agent or a Playbook.
- The Conductor's team inherits the Duty's Approval Mode, since the team joins after the Run was started.
- The frozen declarations of `duty_create` and `duty_update` do not offer the Conductor. A person sets it on the Duty's page, and the Tenant Configurator through `aidash_api`.
