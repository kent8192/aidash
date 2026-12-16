-- Reinhardt has no rollback precondition. PostgreSQL validates this
-- constraint over all rows before a downgrade can discard the retry fence.
ALTER TABLE public.embedding_attempts ADD CONSTRAINT embedding_no_unresolved_downgrade
    CHECK (NOT head OR state IN ('saved', 'reconciled'));
DROP POLICY tenant_isolation ON public.embedding_attempts;
ALTER TABLE public.embedding_attempts NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.embedding_attempts DISABLE ROW LEVEL SECURITY;
