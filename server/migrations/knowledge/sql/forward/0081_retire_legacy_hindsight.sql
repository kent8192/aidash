-- Stage 4 retirement of the legacy Hindsight Built-in Memory engine (ADR 0217, ADR 0218).
-- Drop obsolete gateway row-lock functions before their tables.
DROP FUNCTION public.aidash_lock_run_reads(uuid, bigint);
DROP FUNCTION public.aidash_lock_publication(uuid);
DROP FUNCTION public.aidash_lock_unit(uuid);
DROP FUNCTION public.aidash_lock_bank_settings(uuid);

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
DROP POLICY tenant_isolation ON public.memory_remote_read_gates;
DROP POLICY tenant_isolation ON public.memory_receiver_caches;
DROP POLICY tenant_isolation ON public.memory_units;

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
DROP TABLE public.memory_remote_read_gates;
DROP TABLE public.memory_receiver_caches;
DROP TABLE public.memory_units;
