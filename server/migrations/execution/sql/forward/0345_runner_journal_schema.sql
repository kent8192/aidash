-- ADR 0278: Dedicated `runner` schema for externalized Runner journals,
-- billing allocation receipts, and Active-Standby leader leases.
CREATE SCHEMA IF NOT EXISTS runner;
REVOKE ALL ON SCHEMA runner FROM PUBLIC;

CREATE TABLE IF NOT EXISTS runner.leader_leases (
    lease_name TEXT PRIMARY KEY,
    holder_id TEXT NOT NULL,
    runner_instance UUID NOT NULL,
    fencing_epoch BIGINT NOT NULL CHECK (fencing_epoch >= 1),
    acquired_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS runner.journal_entries (
    entry_key TEXT PRIMARY KEY,
    payload JSONB NOT NULL,
    fencing_epoch BIGINT NOT NULL CHECK (fencing_epoch >= 1),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS runner.allocation_receipts (
    allocation_id UUID PRIMARY KEY,
    runner_instance UUID NOT NULL,
    payload JSONB NOT NULL,
    acknowledged BOOLEAN NOT NULL DEFAULT FALSE,
    released BOOLEAN NOT NULL DEFAULT FALSE,
    quarantined BOOLEAN NOT NULL DEFAULT FALSE,
    fencing_epoch BIGINT NOT NULL CHECK (fencing_epoch >= 1),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS runner_allocation_receipts_pending_idx
    ON runner.allocation_receipts (allocation_id)
    WHERE NOT acknowledged;

CREATE INDEX IF NOT EXISTS runner_allocation_receipts_watch_idx
    ON runner.allocation_receipts (allocation_id)
    WHERE NOT released AND NOT quarantined;
