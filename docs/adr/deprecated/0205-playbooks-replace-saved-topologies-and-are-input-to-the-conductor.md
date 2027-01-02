---
status: deprecated
---

# Playbooks replace saved Topologies and are input to the Conductor

Decided on 2026-12-10 and 2026-12-11 in the Playbook grilling (#1497, decisions 1 to 21). ADR 0176 lets a person save one Topology in the Registry and start a Thread or a Duty with it, and the host applies it exactly as saved. That gives repeatability, but nothing that carries how people who know a kind of work structure it: which Tasks to split out, in what order, and with which seats. A saved Topology also names Agent versions that another Tenant does not have, so it cannot be distributed.

## Decisions

- **One Registry kind, the Playbook, replaces the saved Topology.** A Playbook holds several Tasks with their order and dependencies, each with its own team, in the form of a Task Plan (ADR 0177). It also holds when it suits, the inputs it needs, an example Goal and an instruction for each seat. A one-Task Playbook is what a saved Topology was. The kind `topology` becomes `playbook`.
- **A Playbook is used adapted or as written.** Adapted is the default: the Conductor receives the Playbook as reference material, apart from the requester's instructions, and writes the Task Plan itself. As written keeps the behaviour of ADR 0176 and extends it to several Tasks: the host commits each Task once the results it depends on are confirmed, with no Conductor model call. A Duty always runs its Playbook as written. (Amended by ADR 0263: a Duty may name the Conductor instead of a Playbook.)
- **The Conductor may depart freely, and the host records the departure.** The host derives what changed from the Playbook and the Task Plan. The Conductor supplies only the reason for each change, and a change without a reason is refused. No approval is added, because adding a person, another Node or an External Agent seat already needs the requester's approval (ADR 0193).
- **A seat may be an Open Seat.** A seat carries a recommended Agent, a description, or both. The Conductor fills a seat that has only a description from the Agents approved in the Tenant. A Playbook with an Open Seat cannot be run as written.
- **A seat's version is fixed when the Playbook is used.** A seat names an Agent without a version, and the Topology apply path resolves it (#1471). This differs from a reference inside an Agent definition, which is fixed when that definition is saved.
- **A person approves each exact version, and a Playbook grants nothing.** An unapproved Playbook appears neither in the Conductor's search nor in a person's choices. Tools and Secrets come only from the Agent definitions.
- **A Playbook is a Marketplace Listing.** A recommended Agent that is a Listing is a dependency and installs with it. A Recall stops new use and leaves running Threads alone, because their teams are already validated documents of their own.

## Considered Options

- **Keep the saved Topology and add a second kind for the Conductor's input.** Rejected: a person at Thread start, a Duty and the Marketplace would each face two kinds that differ only in whether seats are filled.
- **Text guidance only, like a Skill.** Rejected: the host could not validate it, the Graph View could not draw it, and the Marketplace could not check it automatically.
- **Let the author mark parts that must not change.** Rejected: judging whether a changed plan still contains "the same" part needs a rule nobody could state. A structure that must hold is run as written.
- **Have the Conductor report its own departures.** Rejected: a seat it dropped and did not mention would go unseen. Both documents are with the host, so the host derives the changes.
- **Fix seat versions when the Playbook is saved.** Rejected: every new Agent version would need a new version of every Playbook that seats it.
- **Carry a Playbook's Agents inside its file.** Rejected: the Marketplace already installs dependencies together; a file carries the Playbook alone and import lists what is missing.

## Consequences

- This amends ADR 0176 (a saved Topology is now a one-Task Playbook run as written) and ADR 0193 (the Playbook stores the `load_balancing` declarations; queue sources and concurrency limits stay out of it).
- The host gains a path that commits Task Plan entries without a Conductor model call. #1418 decision 8 said that only the Conductor starts a Ready Task; that still holds for every Thread not running a Playbook as written.
- Once the Conductor changes the plan of a Thread that runs as written, the Thread counts as adapted and the host commits nothing further.
- Until #1471's resolver is on the same branch, a seat run as written needs an exact version.
- Nested Playbooks, statistics on a Listing and Duty templates that carry a Playbook are left out.
