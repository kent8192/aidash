-- Retain the validator while stored definitions still declare script tools.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND (
     metadata #>> '{config,provider}' = 'integration.script@1'
     OR metadata #>> '{config,transport,transport}' = 'script'
    )
 ) THEN
  RAISE EXCEPTION 'registry 0132_script_tools_descriptor cannot be reversed: definitions declare script tools'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_scripts_0132(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_scripts_0132(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_scripts_0132(jsonb);
END $$;
