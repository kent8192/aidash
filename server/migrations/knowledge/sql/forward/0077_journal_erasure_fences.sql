CREATE FUNCTION public.aidash_memory_erasure_fence() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_TABLE_NAME = 'memory_sources' THEN
        IF TG_OP = 'UPDATE' AND OLD.revocation_kind = 'erasure' THEN
            RAISE EXCEPTION 'Erased memory source';
        END IF;
        IF NEW.source_kind IN ('run','context_journal') AND NEW.revocation_kind IS DISTINCT FROM 'erasure'
            AND NEW.source_key ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' THEN
            IF (SELECT journal_state FROM public.run_context_journals
                WHERE tenant = NEW.tenant AND run_id = NEW.source_key::uuid FOR SHARE) = 'Erased' THEN RAISE EXCEPTION 'Erased journal source'; END IF;
        END IF;
    ELSIF TG_TABLE_NAME = 'memory_document_sources' THEN
        PERFORM 1 FROM public.memory_sources WHERE tenant = NEW.tenant AND id = NEW.source_id
            AND NOT do_not_relearn FOR SHARE;
        IF NOT FOUND THEN RAISE EXCEPTION 'Unavailable memory source'; END IF;
    ELSIF TG_TABLE_NAME = 'memory_amendments' THEN
        IF NEW.erased_at IS NULL THEN
            IF EXISTS (SELECT 1 FROM (
                SELECT s.do_not_relearn FROM public.memory_sources s
                JOIN jsonb_array_elements(NEW.inherited_provenance) p ON s.id = (p->>'source_id')::uuid
                WHERE s.tenant = NEW.tenant FOR SHARE OF s
            ) locked WHERE locked.do_not_relearn) THEN RAISE EXCEPTION 'Erased amendment source'; END IF;
        END IF;
    ELSIF TG_TABLE_NAME = 'memory_documents' THEN
        IF OLD.revoked AND (NOT NEW.revoked OR OLD.body IS DISTINCT FROM NEW.body
            OR OLD.title IS DISTINCT FROM NEW.title OR OLD.metadata IS DISTINCT FROM NEW.metadata)
            AND EXISTS (SELECT 1 FROM public.memory_document_sources d
                JOIN public.memory_sources s ON s.tenant = d.tenant AND s.id = d.source_id
                WHERE d.tenant = OLD.tenant AND d.document_id = OLD.id AND s.do_not_relearn)
            AND (NOT NEW.revoked OR NEW.body <> '' OR NEW.title <> '' OR NEW.metadata <> '{}'::jsonb)
        THEN RAISE EXCEPTION 'Erased memory document'; END IF;
    ELSIF TG_TABLE_NAME = 'memory_document_versions' THEN
        PERFORM 1 FROM public.memory_documents WHERE tenant = NEW.tenant AND id = NEW.document_id AND NOT revoked FOR SHARE;
        IF NOT FOUND THEN RAISE EXCEPTION 'Unavailable memory document'; END IF;
    ELSIF TG_TABLE_NAME = 'memory_closing_prefixes' THEN
        PERFORM 1 FROM public.run_context_journals WHERE tenant = NEW.tenant AND run_id = NEW.run_id
            AND journal_state IN ('Active','Closed') FOR SHARE;
        IF NOT FOUND THEN RAISE EXCEPTION 'Unavailable journal'; END IF;
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER journal_source_fence BEFORE INSERT OR UPDATE ON public.memory_sources
    FOR EACH ROW EXECUTE FUNCTION public.aidash_memory_erasure_fence();
CREATE TRIGGER journal_provenance_fence BEFORE INSERT OR UPDATE ON public.memory_document_sources
    FOR EACH ROW EXECUTE FUNCTION public.aidash_memory_erasure_fence();
CREATE TRIGGER journal_amendment_fence BEFORE INSERT OR UPDATE ON public.memory_amendments
    FOR EACH ROW EXECUTE FUNCTION public.aidash_memory_erasure_fence();
CREATE TRIGGER journal_document_fence BEFORE UPDATE ON public.memory_documents
    FOR EACH ROW EXECUTE FUNCTION public.aidash_memory_erasure_fence();
CREATE TRIGGER journal_version_fence BEFORE INSERT OR UPDATE ON public.memory_document_versions
    FOR EACH ROW EXECUTE FUNCTION public.aidash_memory_erasure_fence();
CREATE TRIGGER journal_prefix_fence BEFORE INSERT OR UPDATE ON public.memory_closing_prefixes
    FOR EACH ROW EXECUTE FUNCTION public.aidash_memory_erasure_fence();

-- A stale worker must not restore the projection even through a direct
-- context update that skips the journal insertion trigger.
CREATE FUNCTION public.aidash_erased_projection_fence() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM public.run_context_journals
        WHERE run_id = NEW.id AND journal_state = 'Erased' AND erasure_pending = false) THEN
        RAISE EXCEPTION 'Erased journal projection';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER journal_projection_fence BEFORE UPDATE OF context ON public.task_executions
    FOR EACH ROW WHEN (OLD.context IS DISTINCT FROM NEW.context)
    EXECUTE FUNCTION public.aidash_erased_projection_fence();
