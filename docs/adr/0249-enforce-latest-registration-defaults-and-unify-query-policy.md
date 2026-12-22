---
status: accepted
---

# Enforce latest registration defaults across layers and unify Query Policy

Decided on 2026-12-22 (tracked in #2134 and #2135). Versioned policy defaults in Aidash had drifted across Rust `#[default]` attributes, `apply_definition_defaults`, system definition builders (`Tenant Configurator`, Built-in Memory), PostgreSQL validator migrations, Marketplace installation overlays, Web UI forms, and evaluation scripts. Separately, Context Source retrieval defaulted to `task-inputs@1` while `accepted-inputs-first@1` existed as an opt-in, and Home and Receiver independently reconstructed semantic query material in different orders during Remote Runs.

## Decisions

- **Single registration-default invariant.** Every new Registry definition must explicitly write every behavior-changing versioned policy into its definition JSON at registration (`apply_definition_defaults`), while the meaning of omitted fields in already-stored definitions stays fixed so saved definitions never silently change meaning on a later upgrade. Prompt caching (`prompt_cache`) is the documented exception because cache optimization is Harness-owned rather than a behavior version (ADR 0115 amendment, ADR 0203).
- **Four-layer drift prevention**, scoped to Registry versioned policies, system definitions, Marketplace installation overlays, and Web UI forms (excluding non-versioned numeric knobs and operational safety settings such as `request_timeout_secs`, `ApprovalMode::Manual`, and `DataProtection`):
  1. **Type layer.** Remove `Default` from versioned policy enums instead of introducing a shared generic trait. Use exhaustive struct destructuring (no `..`) in `apply_definition_defaults`, shared system-definition builders (`Tenant Configurator` and built-in definitions), and Marketplace's live installation path (`crates/aidash-application/src/marketplace/definitions.rs` `protected` + `overlay_config`), classifying every Agent and Model field explicitly as overridable, protected, or dependency-rewritten rather than maintaining unused allowlists (`registry/rules.rs` `validate_override_keys`).
  2. **Persistence layer.** Keep PostgreSQL Registry validator constraints (including Agent and Source validators such as `0058_reference_images.sql` and `0045_context_sources.sql`) synchronized with Rust domain contracts through explicit migrations and PostgreSQL integration tests.
  3. **Guard tests.** Extend `apply_definition_defaults` beyond `agent` and `model` to cover `source` definitions. Guard tests assert that minimal Agent, Model, and Source definitions passed through `apply_definition_defaults`, plus the current version of each system definition across both `system::declarations` and `system::seed` (checked per-ID on the latest version only, leaving pinned historical Conductors untouched), match the latest active policy versions. Temporary phased transitions require an explicit Issue-linked allowlist entry that fails CI once the underlying issue is resolved.
  4. **Web UI and static checks.** Web UI selectors default to empty (delegating defaults to the server) while keeping explicit selections distinct from omission; retire stale `workspace_*` and legacy `skill_*` lists in `web/src/agent-bindings.tsx`. Add a fast build-free check to `scripts/static_checks.py` (CI `scope` job) to block reintroduction of hardcoded UI policy defaults and `#[default]` on legacy policy variants.
- **Unify Context Source Query Policy on `accepted-inputs-first@1`.**
  - Move query material construction (ordering, UTF-8 byte truncation, and digest calculation) into a single shared Domain function called by both Receiver and Home during Remote semantic retrieval (fixing the Home vs Receiver ordering mismatch in `authorization/source/search.rs`, `identity/services/peer/semantic.rs`, and `identity/services/execution.rs`, while preserving Home's independent verification against its own authorized source texts).
  - Run one comparative retrieval quality verification confirming `accepted-inputs-first@1` is acceptable as the universal policy (explicitly accounting for the fact that long recent accepted inputs can truncate the Task seed).
  - Retire `task-inputs@1` (`RetiredQueryPolicy`), make `accepted-inputs-first@1` the sole active Query Policy and omitted default, update the PostgreSQL Source validator, simplify the legacy special-case in `context/sources.rs` Retrieval Key handling, and remove hardcoded `task-inputs@1` defaults from `web/src/context-source-fields.tsx` and `web/src/context-source-model.ts`. Re-evaluate `memory_defaults.rs` once `!2003` merges.
- **Leave `HarnessContract::Structured3` out of scope.** Because `structured@4` is already the default, `structured@3` stays explicitly selectable without widening this change's blast radius.

## Considered Options

- **Define "omitted = LATEST" for every versioned policy.** Rejected: bumping a policy version would silently rewrite the meaning of previously stored definitions that omitted the field. Fixing omitted semantics and writing the active version explicitly on new registrations avoids silent drift.
- **Introduce a shared `VersionedPolicy` trait across all policies.** Rejected: only a small number of versioned policies exist, and capability-dependent choices (`WireApi`, `CacheMode`) do not form a simple linear version order. Removing `Default` plus exhaustive destructuring catches new fields and variants at compile time with less abstraction.
- **Keep `task-inputs@1` as an explicit opt-in option.** Rejected: keeping two query policies preserves mixed-policy admission failures and dual remote verification paths without a demonstrated need for the older ordering once quality verification passes.

## Consequences

- Adding a new policy field to `AgentBindings`, `ModelConfig`, or `SourceDeclaration` fails compilation until `apply_definition_defaults` and Marketplace field classification explicitly handle it.
- Changing any system definition (`Tenant Configurator`, Built-in Memory) requires bumping its version (or an explicit undeployed migration) because `system::seed` rejects in-place byte changes on existing `(id, version)` rows.
- Remote semantic retrieval shares one Domain query-material contract between Home and Receiver, preventing silent `Forbidden` rejections after policy cutover.
