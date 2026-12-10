-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_outcome_0105(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' = 'task_outcome' THEN
  IF value->>'provider' IS DISTINCT FROM 'core.threads@1'
   OR value->>'default_alias' IS DISTINCT FROM 'task_outcome' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_outcome_0105(value || '{"operation":"task_wait","default_alias":"task_wait"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_before_outcome_0105(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
