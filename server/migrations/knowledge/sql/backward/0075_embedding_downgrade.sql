-- Reinhardt has no rollback precondition. PostgreSQL validates this
-- constraint over all rows before a downgrade can discard the retry fence.
ALTER TABLE public.embedding_attempts ADD CONSTRAINT embedding_no_unresolved_downgrade
    CHECK (NOT head OR state IN ('saved', 'reconciled'));
