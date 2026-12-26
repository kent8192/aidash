DROP INDEX IF EXISTS runner.runner_allocation_receipts_watch_idx;
DROP INDEX IF EXISTS runner.runner_allocation_receipts_pending_idx;
DROP TABLE IF EXISTS runner.allocation_receipts;
DROP TABLE IF EXISTS runner.journal_entries;
DROP TABLE IF EXISTS runner.leader_leases;
DROP SCHEMA IF EXISTS runner;
