---
status: accepted
---

# Rust tests use template databases, shared containers, and partition binaries

Decided on 2026-12-25. This governs the Rust test harness, Cargo test target layout, and CI coverage pipeline for both Community and Enterprise workspaces while preserving the E2E-only coverage floor from Issue #1127.

## Context

Rust test execution and build times grew to dominate PR and Release CI (over 26 runner-hours per run, with the `identity` partition reaching 206 minutes on a single shard and seven server build jobs each spending 30 to 84 minutes):

1. Every database-backed test provisioned an empty database, installed three extensions, parsed all 849 `.rs` and 782 `.sql` migration files from disk with `syn` via `FilesystemSource::all_migrations()`, and executed the full migration graph from scratch on a default-durability (`fsync=on`) PostgreSQL container. `native_database::database` additionally started a fresh Docker container per test case and ran `apply_migrations` twice.
2. `TEST_ENVIRONMENT` held only a `Weak<TestEnvironment>`, so serialized suites (`RUST_TEST_THREADS=1`, including `scoped_remote_execution` and peer handoff cases in `conducted_scenarios`) dropped the last strong reference between cases and tore down and restarted both PostgreSQL and NATS containers on every test case.
3. `server/Cargo.toml` declared 92 separate `[[test]]` integration targets, with 61 targets (plus Enterprise tests) pulling `server/src/apps/execution/tests/support/fixtures.rs` and 26 pulling `native_database.rs` via `#[path = ...]`. Every target recompiled the fixture modules and linked `aidash_server` independently with GNU `ld`.
4. CI compiled `aidash_server` seven separate times under `cargo-llvm-cov` (once per server partition) and rebuilt the test PostgreSQL image from scratch on all 14 non-`foundation` shards.

## Decisions

### 1. Two-tier test database isolation with on-demand template cloning

- **Fast shared tier (default for ordinary unit and integration tests)**: Tests share a non-durable PostgreSQL container (`fsync=off`, `synchronous_commit=off`, `full_page_writes=off`, `shared_buffers=256MB`, `tmpfs` for `PGDATA`) and isolate per-test databases by cloning an on-demand migrated template database:
  `CREATE DATABASE <test_db> WITH TEMPLATE aidash_tpl_<hash> STRATEGY FILE_COPY OWNER aidash_owner`.
- `STRATEGY FILE_COPY` is required because PostgreSQL 15+ defaults to `STRATEGY WAL_LOG`, which does not replicate PGroonga index files safely. Non-crash tests set `pgroonga.enable_crash_safe = off` on both the template and cloned databases.
- Template database names incorporate a hash of the active migration roots and file contents (automatically separating Community and Enterprise migration sets). The first test that needs a template acquires a PostgreSQL advisory lock, applies the migration graph and `gateway-grants.sql` once, closes all owner connections to the template database, and releases the lock. Subsequent tests across threads and processes clone concurrently without re-running migrations.
- `native_migrations()` caches the parsed migration graph in memory per migration-root set (`OnceCell` / process cache), and `native_database::database` drops its redundant second `apply_migrations` call (idempotency remains tested by `migrations`).
- **Durable isolated tier (dedicated suites only)**: `migrations`, `database_readiness`, `database_roles`, `framework_regressions`, `isolated_test_environment` callers (`semantic` restart cases, `transaction_protocol` isolated cases, `enterprise` `real_allocation`), and crash-recovery tests continue to start dedicated durable containers and apply full migrations directly.

### 2. Hybrid container ownership

- **Single-command `cargo test` (default)**: Shared PostgreSQL and NATS containers are held for the lifetime of the test process in a process-wide strong cache (`OnceLock`) rather than `Weak`, eliminating container churn between serialized cases. A `#[ctor::dtor]` hook removes process-owned containers and temporary PKI directories on exit. `native_database::database` uses a shared PostgreSQL-only container when NATS is unneeded.
- **External injection (`scripts/test-rust.sh` and CI shards)**: `crates/aidash-test-infra` provides a small `aidash-test-env` binary that reuses the exact Rust PKI, PostgreSQL, and NATS setup (`workload_pki`, `pg_hba`, `pg_ident`, `workload-roles.sql`). When `AIDASH_TEST_POSTGRES_URL` (and optionally `AIDASH_TEST_NATS_URL` / `AIDASH_TEST_PKI_DIR`) are set in the environment, test processes connect to the injected services and never stop or remove them; the outer script's `EXIT` trap invokes `aidash-test-env stop`.

### 3. Ten integration binaries and two-crate test support split

- The 92 `[[test]]` targets in `server/Cargo.toml` are consolidated into **10 binaries**:
  - Six partition binaries under `server/tests/`: `identity`, `execution`, `persistence`, `collaboration`, `federation`, and `knowledge_marketplace`. Application-owned test source files stay in `server/src/apps/.../tests/` and are included as modules.
  - Four isolated binaries retained for suites that mutate process-global state: `execution_pods` (`AIDASH_CAPABILITY_PROFILE`), `page_reading` (`aidash_server::research::configure`), `provider_credentials` (`#[ctor::ctor]` global `tracing` subscriber), and `authority_changes` (`AIDASH_POLICY_WAIT_SECONDS`).
- Shared test helpers move out of `#[path = ...]` into two workspace crates:
  - `crates/aidash-test-infra` (does not depend on `aidash-server`): container lifecycle, external injection, `aidash-test-env` CLI, PKI provisioning, PostgreSQL template cloning, NATS fixture, and `process_authority`. Used by `aidash-server` unit tests (`--lib`), `aidash-server-test-support`, and `enterprise/server`.
  - `crates/aidash-server-test-support` (depends on `aidash-server`): `fixtures`, `application`, `peer`, `federation`, `tenant_roots`, `settings` (using `Build::COMMUNITY.manifest_dir`), `native_database`, and shared HTTP/tool/SSE helpers. Used by the 10 server integration binaries and `enterprise/server` integration tests.
- Splitting into two crates avoids Cargo cyclic `dev-dependencies` type duplication in `aidash-server --lib` tests while preventing `aidash_server` double compilation from a `test-support` feature. Both crates are excluded from the E2E-only production denominator in `scripts/e2e-coverage.toml`.

### 4. Shared CI coverage builds, fast linking, and dependency test profiles

- Full PR E2E coverage enforcement (Issue #1127) and standard `ubuntu-latest` runners remain unchanged.
- CI splits coverage compilation into two jobs: `build-foundation` (`crates/*`) and `build-server` (`aidash-server --lib`, the 10 integration binaries, server `[[bin]]` targets `aidash`/`manage`/`local-dev-db`, and `aidash-test-env`, omitting zero-test `--bins` test harnesses). `aidash_server` is compiled once per run instead of seven times; `build-server` uploads per-partition archives and deletes each `.tar.gz` after upload to stay within runner disk limits.
- Linux CI enables `mold` for linking and caches the `deploy/postgres/Dockerfile` test image via Docker Buildx GitHub Actions cache (`type=gha`).
- CI retains `libtest` with `scripts/rust-test-shard.py`, raises default `RUST_TEST_THREADS` to `4`, and removes blanket single-thread serialization on `scoped_remote_execution` and `conducted_scenarios` where shared template databases eliminate CPU starvation.
- Root and Enterprise `Cargo.toml` set `[profile.test.package."*"] debug = 0` and `opt-level = 2` on heavy pure-compute test dependencies (`syn`, `serde_json`, `sha2`, `ring`, `aws-lc-rs`, `rcgen`, `flate2`). `scripts/test-rust.sh` clears `RUSTC_WRAPPER` only when `--coverage` is enabled so local non-coverage runs keep `sccache`.

## Consequences

- Running a single integration suite now uses the partition binary plus a module filter (for example `cargo test -p aidash-server --test execution core_capabilities::`) except for the four process-isolated binaries. All CI workflows, helper scripts, and `docs/operations/core-capabilities-evidence.json` are updated accordingly.
- Any future integration test that mutates process-global state (environment variables, global tracing subscribers, global singletons) must either avoid process-global mutation or be registered as an isolated `[[test]]` target with its reason documented.
- Any future test that validates crash durability, container restart, or raw migration execution must opt into the durable isolated fixtures (`isolated_test_environment`, `durable_postgres_container`, or `durable_database`) rather than the default fast template path.
