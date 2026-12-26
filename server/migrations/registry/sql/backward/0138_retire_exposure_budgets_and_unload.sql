-- Restores the pre-0138 Agent validator; rewritten Agent rows remain valid
-- under the widened validator.
DO $$
DECLARE original text; restored text;
BEGIN
 original := pg_get_functiondef('public.aidash_agent_before_exposure_retire_0138(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_agent_before_exposure_retire_0138(', 'FUNCTION public.aidash_agent_bindings_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'Agent contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_agent_before_exposure_retire_0138(jsonb);
END $$;
