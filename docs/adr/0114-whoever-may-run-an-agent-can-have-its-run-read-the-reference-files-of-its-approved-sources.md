---
status: accepted
---

# Whoever may run an Agent can have its Run read the Reference files of its approved Sources

Decided on 2026-11-05 for #719. A Reference file used to be readable only by its uploader, so an Agent version shared across a Tenant still failed with `404 reference unavailable` for anyone else. Run admission also asked every subject for `reference.read`, including the Agent, and the default `members` policy has no such action. Now a Run may read the Reference files of a Source when the Agent version binding that Source is approved in the Catalog and the person may run it. The Agent passes through the same rule. Reading happens only inside that Run. Direct download stays with the uploader.

Registering a Source and having it approved is the moment a person makes its files available to the Agent's users, so registration refuses a file the registrant cannot read. Reference Documents and their images already work this way: anyone authorized to run an Agent can cause it to use what is attached to it.

## Considered Options

- **Keep Reference files private to the uploader.** Nothing is ever disclosed by accident, but a project's documents cannot serve a team, and scheduled or delegated Runs under another subject fail. Rejected.
- **Add a Tenant-wide shared document store with its own permissions.** Clearer ownership and sharing, but a second permission model alongside Catalog Approval, for no case that approval does not cover. Rejected.
- **Grant `reference.read` to `members`.** The smallest change, but it would let every member read every Reference in the Tenant, not only those of Agents they may run. Rejected.

## Consequences

- A person who runs the Agent can have the model quote its documents, or read them through their Run's file routes, even without the right to download them. This boundary limits direct access only.
- Files stay usable after the uploader leaves the Tenant. A Tenant Administrator stops them by withdrawing the Source's Catalog Approval. The Run's file routes then refuse as its worker stops, because both run the Use Recheck over the whole Binding (#788). Withdrawal does not reach a copy already made; only revoking the file does. A subject the Tenant's policy grants `reference.delete` can also revoke a file after its uploader leaves, which reaches copies already made in Working Areas (#826).
- Revoking one file refuses new Runs of every Agent version that binds it, and the error names the file's path. A Run never continues with part of its Reference set missing.
- The Registry versions response and the read scoped to one approved Source offer revocation hints for the Source's bound files. The Source-scoped read uses the caller's `registry.read` on that Source. The hints apply the caller's current `reference.delete` policy without recording an authorization decision (#886). A revoke request checks and records its own decision.
- An Area given a Reference set cannot export files to another Node. Revoking a file never locks that Area, because it holds nothing of the file until it copies it. While a copy is there, revoking the file makes the Area unusable, and only the uploader can download the copy as made. In the former Working Area, `file_share` refused a file with Reference provenance. For other files it compared the digest only with the Area's current Reference set. If a later Agent version dropped a Reference, that comparison could no longer identify a shell copy of the file. Editing a copy makes it that person's own file, and this boundary does not follow it: someone who may read a file can already retype it.
- A Run that created a Subnode reads its members' Areas but not their Reference sets, which stay inside the Runs whose Agent versions bind them. A copy a member made is readable.
- The same file-sharing checks apply to attachments in a Run's `thread_message` to its own Thread (#1051). Reference provenance or a matching digest bars the file. An Area holding private originals, Reference text, or received files cannot attach files.
- Who may upload is not changed by this decision.

## Amendment (2026-11-17)

A Run that a Remote Grant started keeps its Agent version's Reference set in its Working Area on the receiving Node and reads it as a local Run does (ADR 0139). Such an Area may send files to that Run's Home through `file_share` or a message, because the receiving Tenant consented by listing those tools in its Federation Tool Allowance; it still sends files to no other Node. Reference files, and copies of them as made, still never leave: the amendment lifts the Area's refusal, not the file rule.

## Amendment (2026-11-21)

For a Run started by a Remote Grant, the receiving Node applies the same rule to the Peer Mapping's mapped subject. The mapped subject must be authorized to run the Agent through `federation.execute`, and the receiving Tenant must approve the Agent version and its Sources in the Catalog. The Run reads only the receiving Tenant's References pinned by that Agent version, inside the Run. The check does not require `reference.read`. Skill Sources use the same rule.

## Scope after the removal of Working Areas

[ADR 0160](deprecated/0160-deliverables-live-in-node-drives.md) retired Working Areas. The rules above for `file_share` and Working Area attachments describe that earlier interface. Each Agent version still pins its own Reference set. [ADR 0162](deprecated/0162-each-node-has-a-shared-scratch-space.md) governs copies into Scratch Space, and ADR 0160 covers Drive publications and Completion Message attachments. These decisions do not promise a digest check against every Reference pinned by earlier Agent versions ([#883](https://github.com/kent8192/aidash/issues/883)).
