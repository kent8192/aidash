-- Retain the validator while stored definitions still declare request_reply.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND metadata #>> '{config,operation}' = 'request_reply'
 ) THEN
  RAISE EXCEPTION 'registry 0134_request_reply cannot be reversed: definitions declare request_reply'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_request_reply_0134(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_request_reply_0134(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_request_reply_0134(jsonb);
END $$;
