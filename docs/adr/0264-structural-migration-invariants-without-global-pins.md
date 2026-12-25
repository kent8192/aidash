# Structural migration invariants without global pins

Decided on 2026-12-25.

`server/src/apps/execution/tests/migrations.rs` and `scripts/static_checks.py` previously pinned three repository-wide literals: the exact head filename of every app (`assert_eq!(head("execution"), ["0335_..."])`), the exact total count of `.state_only(true)` migrations (`201`), and the next sequential probe filename (`0336_policy_probe`). Whenever two PRs added migrations in parallel, the second PR failed `CI scope` on stale literals even when its migration graph was valid, causing cascading false failures across unrelated branches.

We replace those global literal pins with structural invariants that enforce the same safety guarantees without merge collisions:

1. **Single linear head per app.** Both `scripts/static_checks.py` and `migrations.rs` verify that every app has exactly one head (`head(app).len() == 1`), no duplicate migration numbers or names, no missing dependencies, and no cycles.
2. **Floor preservation and state-only naming discipline.** Instead of pinning an exact `state_only` total, `migrations.rs` enforces a floor (`>= 201`) alongside the physical table floor (`>= 117`) and live schema parity (`makemigrations --state-source files --dry-run --check`). `scripts/static_checks.py` rejects any `.state_only(true)` migration that embeds `Operation::RunSQL` or whose filename does not end with `_state.rs`, `_merge.rs`, `_relation.rs`, or `_relations.rs` (preserving the single legacy exception `identity/0009_desktop_sessions.rs`) and forbids reintroducing literal `head("<app>")`, exact `state_only` count, or hardcoded `policy_probe` pins in `migrations.rs`.
3. **Dynamic policy probe numbering.** The `makemigrations --empty --name policy_probe` test in `migrations.rs` computes the expected probe name and parent dependency at runtime from the current `execution` head rather than hardcoding a four-digit prefix.

## Considered Options

- **Keep exact literal pins and provide a regeneration script**: rejected because every parallel migration PR would still fail CI on arrival and require a rebase-and-regenerate round trip before merge.
- **Relax per-file allowlist ratchets (`task_isolation_allowlist.json`, `blocking_io_allowlist.json`, `orm_query_baseline.json`)**: rejected; those allowlists are keyed by `(file, function)` or normalized query, so parallel PRs touching different files do not collide, and keeping stale-entry detection prevents regressions from creeping back under stale counts.
