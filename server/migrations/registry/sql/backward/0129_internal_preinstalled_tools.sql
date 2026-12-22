-- Retain the validator while stored definitions still use Internal Preinstalled tools.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE (kind = 'tool'
    AND metadata #>> '{config,operation}' IN ('memory_list', 'memory_grep', 'memory_read', 'memory_amend'))
    OR (kind = 'agent' AND (metadata #> '{config,remove_default}') ?|
        ARRAY['memory_lookup','memory_edit','memory_list','memory_grep','memory_read','memory_amend'])
 ) THEN
  RAISE EXCEPTION 'registry 0129_internal_preinstalled_tools cannot be reversed: definitions declare Internal Preinstalled tools'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_memory_0129(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_memory_0129(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_memory_0129(jsonb);
 original := pg_get_functiondef('public.aidash_agent_before_memory_0129(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_agent_before_memory_0129(', 'FUNCTION public.aidash_agent_bindings_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'Agent contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_agent_before_memory_0129(jsonb);
END $$;
