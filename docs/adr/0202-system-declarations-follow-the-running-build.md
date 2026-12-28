---
status: accepted
---

# 0202. System declarations follow the running build

Decided on 2026-12-11 in the #1479 grilling (decisions recorded in #1489).

Registry versions are immutable: changed bytes for an existing `id@version` are refused. System declarations, the guides, Skills, tools and Agents a Node declares itself, were held to the same rule. Two checks compared the build's bytes with the stored row: startup seeding, and every read through `system_definition`. Editing a declaration without a version bump, as #1484 did to `conducting-guide@0.1.4`, stopped the server on every database seeded by an older build with `system declaration bytes changed for aidash.conducting-guide@0.1.4`. Rolling back to an older binary failed the other way round. `aidash.file_read@1.2.0` already worked around this by listing two accepted byte versions by hand.

## Decisions

- **The running build owns its system declarations.** At startup a stored system declaration whose bytes differ from the build's is overwritten with the build's bytes, and a `tracing::warn!` names `id@version`. A rollback overwrites the row back the same way.
- **Reads stop comparing.** Each server returns its own build's declaration. During a rolling deploy, old and new Pods each serve their own text. The stored row must still exist. New Runs pin the local declaration and its digest, even when another Pod has updated the row. A Catalog Approval does not change which bytes the server returns.
- **Historical declarations.** Startup installs and repairs `aidash.agent_discover` versions 1.1.0, 1.2.0 and 1.3.0 so that exact Bindings remain available on fresh and upgraded Registries (#1471).
- **Only system declarations.** Seeding is the only writer that may replace bytes. A writer that serves Tenant registration keeps refusing, so Tenant Registry entries stay immutable per version.
- **The hand-written `aidash.file_read@1.2.0` exception is removed.** The build declares one `1.2.0` variant, and it replaces any other.

## Considered options

- **Keep refusing and require a version bump for every edit.** It protects pins by identity, but a text edit then needs a new version and a migration of every pin, and a forgotten bump stops startup.
- **Compare on read but accept either side's bytes.** It keeps a check that can fail during a rolling deploy and gives no single source of truth.

## Consequences

- A system declaration's `id@version` no longer identifies its bytes across builds. Anything that keys on a declaration's content sees the change on the next read: a Binding snapshot pins a digest of the entry, and a Run admitted before a rollout that changed those bytes is refused with "admitted definition changed: `id@version`" when it rechecks. The refusal names the first changed definition it finds, because a Run pins dozens of them and nothing else tells a person which one an update replaced (#2706). A federation peer on another build compares digests against its own row and can refuse the same way until both Nodes run the same build.
- Approvals and the Authorization Catalog are keyed by `id@version`, not by bytes, so they stay in place. Seeding does not carry approvals again for an overwritten row.
- A semantic change to a declaration (a different schema or behaviour) should still take a new version, because the pins above are the only protection for Runs in flight.
