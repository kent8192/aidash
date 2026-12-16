-- Validating a temporary constraint sees every tenant even for a migration
-- role subject to forced RLS. Keep both locks until the fence is removed.
ALTER TABLE public.task_executions ADD CONSTRAINT execution_drain_placement_waits
    CHECK (pending #> '{recovery,placement}' IS NULL);
ALTER TABLE public.core_operations ADD CONSTRAINT execution_drain_prepared_placements
    CHECK (state <> 'prepared' OR
           (result->'placement_wait' IS NULL AND result->'placement_recheck' IS NULL));
ALTER TABLE public.task_executions DROP CONSTRAINT execution_drain_placement_waits;
ALTER TABLE public.core_operations DROP CONSTRAINT execution_drain_prepared_placements;
DROP TRIGGER aidash_prepared_placement_fence ON public.core_operations;
DROP FUNCTION public.aidash_prepared_placement_fence();
