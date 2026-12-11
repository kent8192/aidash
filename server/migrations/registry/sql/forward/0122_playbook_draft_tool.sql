-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- Validate the current Conductor's authoring operation with its task-plan provider.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_playbook_draft_0122(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' = 'playbook_draft' THEN
  IF value->>'provider' IS DISTINCT FROM 'core.conductor@1'
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_playbook_draft_0122(value || '{"operation":"task_plan_read","default_alias":"task_plan_read"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_before_playbook_draft_0122(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
