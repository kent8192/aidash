-- Retain the validator while stored definitions still declare collection tools.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND (
     metadata #>> '{config,provider}' = 'core.collections@1'
     OR metadata #>> '{config,operation}' IN ('collection_create', 'collection_rule_set', 'record_query', 'record_write')
    )
 ) THEN
  RAISE EXCEPTION 'registry 0130_collection_tools cannot be reversed: definitions declare collection tools'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_collections_0130(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_collections_0130(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_collections_0130(jsonb);
END $$;
