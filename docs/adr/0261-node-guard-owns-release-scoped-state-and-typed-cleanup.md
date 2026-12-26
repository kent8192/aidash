---
status: accepted
---

# 0261. Node Guard owns release-scoped state and typed runtime cleanup

Decided on 2026-12-22 to resolve #2125 and its underlying structural defects in `aidash-node-guard` and the Helm execution chart.

## Context

Previously, when `execution.paths.guardState` was omitted, the Helm chart derived `/var/lib/aidash-node-guard/<release>` while still mounting the shared host directory `/var/lib/aidash-node-guard` as `AIDASH_GUARD_LEGACY_STATE`. `aidash-node-guard watch` copied all terminated or exited legacy records without checking their `native_cleanup_namespace` or `native_cleanup_root`, enqueued every copied tombstone into `runtime-cleanup/`, and processed one queue entry per 200ms tick. Because `delete()` rejected foreign-namespace entries with `"cleanup owner mismatch"` without removing them, thousands of foreign records stayed in the queue permanently and starved legitimate `runsc delete --force` calls past the Runner's 70-second admission Pod deletion timeout, while the main watch loop reparsed every settled JSON file every 200ms.

## Decisions

- **Retire shared legacy state migration.** Remove `AIDASH_GUARD_LEGACY_STATE`, `adopt()`, `migrate()`, and the Helm `legacy-state` hostPath mount. Every Node Guard owns only its release's isolated state directory and never scans or copies records from a shared parent directory.
- **Scope default guard state by both namespace and release.** Derive the default `execution.paths.guardState` as `/var/lib/aidash-node-guard/<Release.Namespace>/<Release.Name>`, and `nodeCache` the same way, so no two releases collide on `watch.lock` or state files on a shared Cluster Node. The names are separate path components: joined with `-`, `(team-blue, worker)` and `(team, blue-worker)` would share one directory.
- **Enforce strict ownership at every cleanup boundary.** Classify persisted records into `Owned` (`native_cleanup_namespace == host::namespace()` and `native_cleanup_root == host::runtime()`), `Foreign`, and `LegacyUnknown`. Never fabricate missing ownership fields in `handoff()`. Only `Owned` records are enqueued into `runtime-cleanup/`.
- **Separate cleanup failures by type without `anyhow`.** Replace `anyhow` in `aidash-node-guard` with typed `thiserror` errors (`GuardError` and `CleanupFailure`):
  - `Foreign` (explicit owner mismatch or foreign Pod namespace observed via `ctr`): log once and unlink immediately so already-polluted queues self-heal.
  - `Corrupt` (malformed JSON, filename/container ID mismatch, execution binding changed, non-terminated queue record): log once and move into `runtime-cleanup-quarantine/`, bounded to 100 entries (oldest evicted first) and a 7-day TTL.
  - `Busy` (non-blocking lock contention): skip silently and retry without inflating backoff or log noise.
  - `Transient` (runtime command failures, timeouts, stopping sentry): retry with exponential backoff (200ms up to 30s) and log only when the error summary changes.
- **Drain runtime cleanup in batches and skip settled tombstones.** Process due queue entries in batches (longest due first: a new entry is due when first seen and a failed one when its backoff ends, so neither starves the other; sharing one `runsc list --quiet` inventory per batch) without sleeping 200ms per skipped or failed item. Cache stat metadata `(ino, mtime, mtime_nsec, len)` for settled tombstones in `watch()` so completed records are not reopened and reparsed every tick.
- **Attempt synchronous best-effort runtime deletion on `terminate`.** After persisting termination proof and durable cleanup handoff in `stopped()`, release the area lock (keeping only the container lock) and attempt one short-timeout (5s) `runsc delete --force`. On success, unlink `runtime-cleanup/<cid>.json` immediately; on failure, still return `termination_confirmed: true` and let the async queue retry. The watchdog, whose one loop checks every sandbox's deadline, never deletes inline and leaves its terminations to the queue. Also unlink `runtime-cleanup/<cid>.json` when explicit `"delete"` succeeds.
- **Garbage-collect settled tombstones after retention.** Record `terminated_at` when stopping a sandbox and sweep settled `<area>.json` tombstones (cleanup handed off and no pending `runtime-cleanup/<cid>.json`) older than `AIDASH_GUARD_TOMBSTONE_RETENTION_SECONDS` (default 7 days, falling back to file mtime when `terminated_at` is absent). Never unlink lock files.

## Considered Options

- **Keep opt-in `AIDASH_GUARD_LEGACY_STATE` with an ownership filter.** Rejected: no deployment configuration depends on migrating pre-release single-directory state, and keeping the shared parent mount retains unnecessary host attack surface and `migration.lock` contention across releases.
- **Keep `runtime-cleanup/` quarantine unbounded or omit quarantine entirely.** Rejected: unbounded quarantine risks `/var/lib` DiskPressure on a Cluster Node under a fault loop, whereas a bounded 100-entry / 7-day quarantine preserves recent corrupt-record evidence without risking node exhaustion.
- **Only call explicit `"delete"` from `admission.rs` without inline delete on `"terminate"`.** Rejected: inline best-effort delete after releasing the area lock decouples synchronous Pod deletion from background queue lag for every caller (admission, ephemeral profiles, and Execution Pods) with no Runner protocol change.

## Consequences

- Existing nodes whose release-scoped `runtime-cleanup/` already holds foreign records automatically self-heal on upgrade as the new binary drains and unlinks `Foreign` entries in seconds.
- Removing `anyhow` from `aidash-node-guard` eliminates runtime `downcast_ref` checks (`CacheFull`, `io::Error`) and serves as the first step toward banning `anyhow` across all workspaces (tracked in #2142 to avoid colliding with the active #2117/#2119 Runner refactor).
