-- Retain the validator while a stored definition still uses this provider operation.
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS (
  SELECT 1 FROM registry
  WHERE kind = 'tool' AND metadata #>> '{config,operation}' = 'external_agent_delegate'
 ) THEN
  RAISE EXCEPTION 'registry 0110_external_agent_descriptor cannot be reversed: definitions declare external_agent_delegate'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_external_agent_0110(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_external_agent_0110(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_external_agent_0110(jsonb);
END $$;
