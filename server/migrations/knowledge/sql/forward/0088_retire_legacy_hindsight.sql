-- Stage 4 retirement of the legacy Hindsight Built-in Memory engine (ADR 0241, ADR 0242).
SET LOCAL aidash.scope = 'deployment';

-- Jobs of the retired engine: its own inputs, and learning inputs that name no
-- Dreaming Episode and so could only have written units. The worker no longer
-- reads any of them, and a job it cannot read would stay due forever.
DELETE FROM public.memory_engine_jobs
WHERE input->>'kind' IS NULL
   OR input->>'kind' NOT IN ('versioned_source', 'closing_run')
   OR jsonb_typeof(input->'episode') IS DISTINCT FROM 'object';

-- Thread index entries of units: retire their vectors, then leave a tombstone.
UPDATE public.semantic_points SET retired = true, next_attempt = CURRENT_TIMESTAMP
WHERE NOT retired AND entry_id IN (
    SELECT id FROM public.semantic_entries WHERE source->>'kind' = 'unit'
);
UPDATE public.semantic_entries
SET deleted = true, state = 'DELETED', last_error = NULL, updated_at = CURRENT_TIMESTAMP,
    source = jsonb_build_object('kind', 'memory', 'text', '')
WHERE source->>'kind' = 'unit';

-- Receipts of remote searches no longer carry recalled units.
UPDATE public.semantic_remote_receipts SET receipt = receipt - 'memory' WHERE receipt ? 'memory';
UPDATE public.semantic_remote_operations SET receipt = receipt - 'memory' WHERE receipt ? 'memory';

-- Drop obsolete gateway row-lock functions before their tables.
DROP FUNCTION public.aidash_lock_run_reads(uuid, bigint);
DROP FUNCTION public.aidash_lock_publication(uuid);
DROP FUNCTION public.aidash_lock_unit(uuid);
DROP FUNCTION public.aidash_lock_bank_settings(uuid);
DROP FUNCTION public.aidash_lock_sharing();
DROP FUNCTION public.aidash_lock_tenant();

-- Remove forced RLS policies explicitly before dropping the retired tables.
DROP POLICY tenant_isolation ON public.memory_unit_origins;
DROP POLICY tenant_isolation ON public.memory_unit_run_origins;
DROP POLICY tenant_isolation ON public.memory_unit_retention;
DROP POLICY tenant_isolation ON public.memory_bank_decay;
DROP POLICY tenant_isolation ON public.memory_bank_policy_changes;
DROP POLICY tenant_isolation ON public.memory_bank_settings;
DROP POLICY tenant_isolation ON public.memory_history;
DROP POLICY tenant_isolation ON public.memory_dependencies;
DROP POLICY tenant_isolation ON public.memory_publications;
DROP POLICY tenant_isolation ON public.memory_purge_jobs;
DROP POLICY tenant_isolation ON public.memory_candidate_reviews;
DROP POLICY tenant_isolation ON public.memory_candidates;
DROP POLICY tenant_isolation ON public.memory_receipts;
DROP POLICY tenant_isolation ON public.memory_run_reads;
DROP POLICY tenant_isolation ON public.memory_run_read_gates;
DROP POLICY tenant_isolation ON public.memory_remote_reads;
DROP POLICY tenant_isolation ON public.memory_receiver_caches;
DROP POLICY tenant_isolation ON public.memory_units;
DROP POLICY tenant_isolation ON public.memory_tenant_scope;

-- Drop dependent tables before memory_units (foreign keys reference memory_units).
DROP TABLE public.memory_unit_origins;
DROP TABLE public.memory_unit_run_origins;
DROP TABLE public.memory_unit_retention;
DROP TABLE public.memory_bank_decay;
DROP TABLE public.memory_bank_policy_changes;
DROP TABLE public.memory_bank_settings;
DROP TABLE public.memory_history;
DROP TABLE public.memory_dependencies;
DROP TABLE public.memory_publications;
DROP TABLE public.memory_purge_jobs;
DROP TABLE public.memory_candidate_reviews;
DROP TABLE public.memory_candidates;
DROP TABLE public.memory_receipts;
DROP TABLE public.memory_run_reads;
DROP TABLE public.memory_run_read_gates;
DROP TABLE public.memory_remote_reads;
DROP TABLE public.memory_receiver_caches;
DROP TABLE public.memory_units;

-- Only the recall of units read how far a Tenant lets its Agents share memory.
DROP TABLE public.memory_tenant_scope;
