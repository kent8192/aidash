-- Retain the validator while stored definitions still declare event_emit or event_cancel.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND metadata #>> '{config,operation}' IN ('event_emit', 'event_cancel')
 ) THEN
  RAISE EXCEPTION 'registry 0124_event_emit_tools cannot be reversed: definitions declare event tools'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_event_emit_0124(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_event_emit_0124(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_event_emit_0124(jsonb);
END $$;
