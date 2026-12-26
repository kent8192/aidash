-- Retain the validator while stored Agent definitions still declare prompt_cache_ttl.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'agent' AND (metadata->'config') ? 'prompt_cache_ttl'
 ) THEN
  RAISE EXCEPTION 'registry 0138_prompt_cache_ttl cannot be reversed: definitions declare prompt_cache_ttl'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_agent_before_prompt_cache_ttl_0138(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_agent_before_prompt_cache_ttl_0138(', 'FUNCTION public.aidash_agent_bindings_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'Agent contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_agent_before_prompt_cache_ttl_0138(jsonb);
END $$;
