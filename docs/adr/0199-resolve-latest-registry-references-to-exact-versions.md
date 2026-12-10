---
status: accepted
---

# Resolve Registry references to exact versions

A Registry reference may name an exact version or select `latest`. Omitting the version selects `latest`. Select the highest stable SemVer usable on the Node from its Tenant's Registry, including Carried Approvals. A pre-release requires an exact version. A Marketplace update must first become a definition in the Tenant's Registry and receive Approval.

Resolve a Topology's references when it is applied. Record exact versions in the applied Topology, transitioning to the Subnode Journal with [#1469](https://github.com/kent8192/aidash/issues/1469). The receiving Node resolves its own references under its own authority. A definition's bindings resolve when its version is saved, and a Run uses those pinned bindings. A Node default resolves when the Run starts and holds for that Run.

Exact-only inputs make a person or Conductor repeat the Registry's version selection. Keeping `latest` floating in a stored Topology would let an Approval silently change its members. Resolving at each Run would let two Runs in the same applied Topology use different versions. Pinning at the owning boundary preserves the Approval and version identity of what was applied, saved, or started.

Decision 16 through 21 in [#1468](https://github.com/kent8192/aidash/issues/1468).

🤖 Generated with [Codex](https://openai.com/codex/)
