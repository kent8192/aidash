# Drive publication checks what was read and merges by file kind

Decided on 2026-12-02 for #1241. Amends [ADR 0160](deprecated/0160-deliverables-live-in-node-drives.md).

## Read dependencies

A Drive read through a managed path records a read dependency. Managed paths are `file_read` of a Drive path and a pinned Drive snapshot. A read dependency records:

- the path, its version and its digest, or that the path was expected to be absent;
- for prefix reads, the membership of the prefix.

These records are separate from the authorization and provenance records of Drive reads. Reads made by shell commands or outside services are not recorded and are outside the guarantee.

A publication that carries read dependencies is checked in the same short transaction as its write bases, under the Drive row lock. A change to anything it read refuses it. This covers:

- a file deleted and recreated;
- a file that was expected to be absent and now exists;
- a prefix that gained or lost a file.

A publication without read dependencies keeps the path check of ADR 0160. No mode needs to be chosen.

## Merging

When a path conflicts, Aidash tries to merge it against the version the publication started from:

- **Identical changes** are taken once.
- **UTF-8 text** is merged line by line in three ways. Overlapping changes conflict.
- **JSON, YAML and TOML** are merged key by key. The same key changed on both sides conflicts.
- **CSV** is merged by a key column the Agent names, which is remembered for that Drive File. Without a key it is merged as text. A changed header, or the same key and cell changed on both sides, conflicts.
- **Jupyter notebooks** are merged by cell id. A notebook without cell ids conflicts. Outputs follow the side whose source wins. Outputs changed on both sides of an unchanged source conflict.
- **Lockfiles** always conflict, because a key-wise merge does not keep their dependencies consistent.
- **Binary files** always conflict.

A merged publication is published only if every conflicting path merged. Its read dependencies, and the Goal evidence that depended on them, are then checked again. Otherwise the publication returns the conflicts:

- each path;
- the kind of conflict;
- the expected and current versions and digests;
- whether the conflict could be merged.

It never includes content the caller may not read. The operation receipt stays idempotent.

Task Layer Fold ([ADR 0180](deprecated/0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md)) uses the same engine.

## Considered options

- **Path conflicts only (ADR 0160).** Two Tasks that each read the other's file can both publish and break an invariant that spans both files (write skew).
- **A mode flag chosen by the Agent.** It is redundant: carrying dependencies already says the work depends on them.
- **Track every read in the Pod (FUSE).** It costs every command, and it still cannot see reads from outside services.
- **Text merge only.** Structured files such as JSON configs and notebooks would conflict on unrelated edits.

## Consequences

- The Drive row lock is held only for validation and the version write. Hashing and upload happen before it.
- No cross-Node or outside-system transaction is implied.
