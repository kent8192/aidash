-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_task_plan_0110(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' IN ('task_plan_read', 'task_plan_apply', 'task_plan_confirm', 'task_plan_reject', 'task_plan_observe') THEN
  IF value->>'provider' IS DISTINCT FROM 'core.conductor@1'
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_task_plan_0110(value || '{"operation":"topology_check","default_alias":"topology_check"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_before_task_plan_0110(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
