---
status: accepted
---

# Conducted Agents use their own Bindings

The Conductor's discretion over the work plan covers Task decomposition and each Task's Topology. Within that Topology, its execution choices for an Agent Participant are the approved Agent version and, if that version has no model, an approved model. This amends the per-Participant tool and Secret selection in [ADR 0174](deprecated/0174-a-conductor-settles-designs-and-judges-every-request-and-never-does-the-work.md) and [ADR 0175](deprecated/0175-a-team-is-a-topology-document-that-the-host-validates-whole.md) for [#1339](https://github.com/kent8192/aidash/issues/1339).

The Conductor proposes the Goal for the requester to approve and assesses the returned work against that Goal. The independent Judge then assesses the final answer, as defined in ADR 0174.

The Agent's admitted Binding snapshot supplies its Skills and working capabilities. The host applies the inherited requester authority and current policy, Catalog Approval and invocation checks. An authorized bound Skill can be discovered, loaded and read under the Agent's Exposure policy. Running any bundled script requires the normal tool permissions for its execution. The Topology supplies the communication operations required by its declared relationships.

This is a breaking change to the conducted Topology contract. Documents with the former per-Participant `tools` or `secrets` fields are invalid under the new contract and require a new Topology document.
