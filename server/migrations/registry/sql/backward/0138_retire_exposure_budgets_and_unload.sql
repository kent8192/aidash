-- Restores the pre-0138 Agent and descriptor validators; rewritten Agent rows
-- remain valid under the widened validators.
DO $$
DECLARE original text; restored text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_before_exposure_retire_0138(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_exposure_retire_0138(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_exposure_retire_0138(jsonb);

 original := pg_get_functiondef('public.aidash_agent_before_exposure_retire_0138(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_agent_before_exposure_retire_0138(', 'FUNCTION public.aidash_agent_bindings_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'Agent contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_agent_before_exposure_retire_0138(jsonb);
END $$;
