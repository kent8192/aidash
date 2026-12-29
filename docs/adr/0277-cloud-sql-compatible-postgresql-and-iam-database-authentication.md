---
status: proposed
---

# 0277. Cloud SQL-compatible PostgreSQL and IAM database authentication

Decided on 2026-12-26. Amends [ADR 0009](0009-gcp-environments-share-one-gke-cluster-with-pinned-gvisor.md), [ADR 0023](0023-postgres-pgvector-pgroonga-is-the-memory-backend-qdrant-removed.md), [ADR 0198](0198-cells-of-plain-postgresql.md), [ADR 0200](0200-workload-certificates.md), and [ADR 0241](0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md).

## Context

[ADR 0009](0009-gcp-environments-share-one-gke-cluster-with-pinned-gvisor.md) rejected Cloud SQL and AlloyDB because Aidash migrations required two custom native extensions that neither managed service supports: `pg_jsonschema` (`public.jsonschema_is_valid` in Registry `CHECK` constraints) and `pgroonga` (full-text search and `pgroonga_query_expand` on `memory_documents`). In addition, [ADR 0200](0200-workload-certificates.md) required every PostgreSQL connection to authenticate with a Deployment-issued Workload Certificate (`cert clientname=DN`) and enforced `COALESCE(SYSTEM_USER LIKE 'cert:%', false)` at connection startup, which Cloud SQL does not allow because operators cannot supply a custom `pg_hba.conf` client CA. As a result, GCP Environments ran single-replica PostgreSQL `StatefulSet` Pods on persistent disks inside GKE.

We remove both unsupported extensions and add Cloud SQL IAM database authentication so managed deployments run on Cloud SQL for PostgreSQL 17 while local development remains self-contained on standard local PostgreSQL 17.

## Decisions

1. **Retire `pg_jsonschema` and validate JSON Schemas at the Rust boundary.** We remove `CREATE EXTENSION pg_jsonschema`, `public.jsonschema_is_valid(...)` calls in Registry table `CHECK` constraints and `public.aidash_package_entry_shape_is_valid`, and the `pg_jsonschema 0.3.4` startup checks in `local-dev-db` and `setup_roles.rs`. Database `CHECK` constraints continue enforcing structural JSONB types (`jsonb_typeof(...) = 'object'` and required keys), while full JSON Schema meta-validation runs in `aidash-domain` and `server` before any Registry write or Marketplace import.
2. **Replace `pgroonga` with `pg_trgm` and application-side synonym expansion.** We remove `CREATE EXTENSION pgroonga`, `pgroonga_crash_safer` server flags, `pgroonga_command` diagnostic flushes, and the `USING pgroonga` index on `memory_documents`. In their place, we enable `CREATE EXTENSION IF NOT EXISTS pg_trgm` alongside `vector` (`pgvector`, which Cloud SQL supports) and index `memory_documents` (`title`, `body`) with GIN `gin_trgm_ops`. Non-regex `memory_grep` queries in `memory_lookup.rs` and candidate lookups in Dreaming `reconciliation_store.rs` use `pg_trgm`-backed substring and token predicates so Japanese and multilingual matching continue working identically across Cloud SQL and local PostgreSQL. `memory_lookup::glossary` reads matching rows from `memory_synonyms` and expands them into bounded SQL `OR` predicates in Rust instead of calling `pgroonga_query_expand`.
3. **Run Cloud and Dedicated databases on Cloud SQL and keep nonproduction instances always on.** GCP deployments retire the in-cluster `postgres` `StatefulSet` from `enterprise/infra/gcp/helm/environment/templates/state.yaml` and provision Cloud SQL for PostgreSQL 17 over Private IP:
   - Production uses a dedicated Regional High Availability Cloud SQL instance.
   - Nonproduction Environments (`develop`, `test`, and `pr-N`) share one always-on Cloud SQL instance with an isolated logical database and role set per Environment. We do not toggle `activation_policy` for idle shutdown ([ADR 0276](0276-stateless-workloads-and-externalized-durable-state.md)). Destroying an Environment drops only its logical database and Environment-scoped database users.
   - Each Cell ([ADR 0198](0198-cells-of-plain-postgresql.md)) maps to its own Cloud SQL database (or dedicated instance as a Cell grows) with identical extensions (`vector` and `pg_trgm`).
4. **Enforce mode-specific passwordless authentication while preserving per-role privileges.** Every environment preserves the same least-privilege PostgreSQL roles (`aidash_owner`, `aidash_server`, `aidash_worker`, `aidash_egress`, `aidash_preview`, `aidash_runner`, and `aidash_memory_recovery`), `SECURITY DEFINER` lock helpers, and row-level security policies. Connection authentication and the startup identity check in `server/src/database/workload.rs` select one explicit mode from settings:
   - **Cloud SQL IAM mode (`cloud_sql_iam`, Cloud and Dedicated).** Each Kubernetes `ServiceAccount` binds via Workload Identity to a role-specific GCP service account (`aidash_server`, `aidash_worker`, and peers), connects through Cloud SQL IAM database authentication (via Cloud SQL Auth Proxy or an IAM connector over TLS) with no static password, and verifies at pool checkout that the authenticated database principal matches the expected IAM user and granted Aidash role.
   - **Workload Certificate mode (`workload_certificate`, Self-hosted Kubernetes).** Retains [ADR 0200](0200-workload-certificates.md) mTLS client certificates and `SYSTEM_USER LIKE 'cert:%'` verification for in-cluster or operator-managed PostgreSQL.
   - **Local mode (`local`, local development and tests).** Permits standard local PostgreSQL socket or password connections on stock PostgreSQL 17 (`vector` and `pg_trgm` only) without custom container images or Workload Certificate issuers.
5. **Pre-release schema cutover.** Because no v0.1.0 production database exists yet, we update the baseline and forward schema migrations directly for clean database creation rather than maintaining dual PGroonga and `pg_trgm` execution paths.

## Considered options

- **Keep PostgreSQL inside GKE under an operator such as CloudNativePG to retain `pgroonga` and `pg_jsonschema`.** Rejected. Operating database storage, major upgrades, point-in-time recovery, and zonal failover inside GKE adds ongoing infrastructure burden for two extensions whose narrow uses (`CHECK` meta-validation and `memory_documents` keyword lookup) have portable replacements.
- **Replace `pgroonga` with PostgreSQL built-in `tsvector` alone.** Rejected. Standard `tsvector` dictionaries lack Japanese and CJK tokenization without custom extensions, whereas `pg_trgm` comes pre-installed on Cloud SQL and indexes multilingual substrings consistently.
- **Stop the shared nonproduction Cloud SQL instance automatically when all nonproduction Environments are idle.** Rejected. Multi-minute Cloud SQL cold starts complicate preview wake-ups and shared-instance coordination, and nonproduction Environments no longer run automatic idle shutdown ([ADR 0276](0276-stateless-workloads-and-externalized-durable-state.md)).
- **Authenticate to Cloud SQL with static per-role passwords stored in Secret Manager.** Rejected. Workload Identity with Cloud SQL IAM database authentication preserves passwordless short-lived credentials per workload role.

## Consequences

- Local contributors and CI can use standard PostgreSQL 17 packages plus `pgvector` (`pg_trgm` ships in `postgresql-contrib`) without compiling `pg_jsonschema` or installing PGroonga repositories.
- `pg_trgm` GIN indexes are larger than PGroonga indexes and lack morphological ranking, which is acceptable for bounded `MemoryScope` document collections navigated via progressive `Memory Lookup` ([ADR 0241](0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md)).
- Bypassing the Rust application with manual `psql` superuser `INSERT` statements into `registry` no longer runs `jsonschema_is_valid` inside a `CHECK` constraint. All application and migration writes still validate schemas in Rust.
