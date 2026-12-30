# Built-in Memory evaluation

Built-in Memory stores versioned Markdown documents and reads them with `Memory
Lookup` ([ADR 0241](adr/0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md),
[ADR 0242](adr/deprecated/0242-dreaming-separates-personal-node-and-tenant-scopes-and-rebuilds-documents-on-source-revocation.md)).
The harnesses for Issue #122 measured the Memory unit API of the retired
Hindsight engine. They were removed with it (#1981): the bilingual extraction
and recall runner, the Run memory supply runner, the fixed-task memory matrix
and the `native-memory` cluster profile. Earlier reports stay in
[`docs/evaluation/`](evaluation) as records of that engine.

## What is not measured

ADR 0242 names benchmark metrics and failure scenarios to verify before the
Hindsight removal. The owner decided on 2026-12-24 to remove the engine without
the real-model part of that gate. No result exists yet for:

- the A1 target: at least 3 of 4 facts stored within 10 minutes;
- lookup precision, latency and cost at 1,000 to 100,000 episodes;
- `Memory Lookup` compared with `Memory Semantic Search`;
- generalization to unseen tasks and the over-generalization rate.

Deterministic tests cover document scopes, provenance, revocation, amendment
and publication. They do not establish the answer quality of a real model.
