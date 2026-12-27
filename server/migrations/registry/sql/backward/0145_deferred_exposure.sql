-- Restore validation. Retired default removals are not recoverable.

DO $$
BEGIN
 EXECUTE replace(pg_get_functiondef('public.aidash_agent_bindings_before_deferred_0145(jsonb)'::regprocedure),
  'FUNCTION public.aidash_agent_bindings_before_deferred_0145(', 'FUNCTION public.aidash_agent_bindings_is_valid(');
END $$;
DROP FUNCTION public.aidash_agent_bindings_before_deferred_0145(jsonb);

DO $$
BEGIN
 EXECUTE replace(pg_get_functiondef('public.aidash_descriptor_before_deferred_0145(jsonb)'::regprocedure),
  'FUNCTION public.aidash_descriptor_before_deferred_0145(', 'FUNCTION public.aidash_descriptor_is_valid(');
END $$;
DROP FUNCTION public.aidash_descriptor_before_deferred_0145(jsonb);
