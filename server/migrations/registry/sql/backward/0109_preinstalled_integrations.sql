-- Preserve immutable definitions on rollback.
DO $$
DECLARE original text; copied text;
BEGIN
 IF EXISTS(SELECT 1 FROM registry WHERE kind = 'tool' AND metadata #>> '{config,tier}' = 'preinstalled'
    AND metadata #>> '{config,provider}' IN ('integration.mcp@1', 'integration.http@1')) THEN
  RAISE EXCEPTION 'registry 0109_preinstalled_integrations cannot be reversed: definitions declare Preinstalled integrations'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid_before_preinstalled_0109(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid_before_preinstalled_0109(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE copied;
 DROP FUNCTION public.aidash_descriptor_is_valid_before_preinstalled_0109(jsonb);
END $$;
