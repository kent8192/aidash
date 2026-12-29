CREATE SCHEMA runner;
REVOKE ALL ON SCHEMA runner FROM PUBLIC;

-- Active-Standby leadership with fencing epochs.
CREATE TABLE runner.leader_leases (
    lease_name TEXT PRIMARY KEY,
    holder_id TEXT NOT NULL,
    runner_instance UUID NOT NULL,
    fencing_epoch BIGINT NOT NULL CHECK (fencing_epoch >= 1),
    acquired_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL
);

-- Session commitments, fenced sessions, image pulls and volume sweep metadata.
CREATE TABLE runner.journal_entries (
    entry_key TEXT PRIMARY KEY,
    payload JSONB NOT NULL,
    fencing_epoch BIGINT NOT NULL CHECK (fencing_epoch >= 1),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- The outbox of terminal receipts and recovery holds, one row per allocation.
CREATE TABLE runner.allocation_receipts (
    allocation_id UUID PRIMARY KEY,
    runner_instance UUID NOT NULL,
    payload JSONB NOT NULL,
    acknowledged BOOLEAN NOT NULL DEFAULT FALSE,
    released BOOLEAN NOT NULL DEFAULT FALSE,
    quarantined BOOLEAN NOT NULL DEFAULT FALSE,
    fencing_epoch BIGINT NOT NULL CHECK (fencing_epoch >= 1),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX runner_allocation_receipts_pending_idx
    ON runner.allocation_receipts (allocation_id) WHERE NOT acknowledged;

CREATE INDEX runner_allocation_receipts_watch_idx
    ON runner.allocation_receipts (allocation_id) WHERE NOT released AND NOT quarantined;
