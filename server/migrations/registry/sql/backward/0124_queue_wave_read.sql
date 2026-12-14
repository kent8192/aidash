-- Retain the validator while stored definitions still use the wave lookup.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND metadata #>> '{config,operation}' = 'queue_wave_read'
 ) THEN
  RAISE EXCEPTION 'registry 0124_queue_wave_read cannot be reversed: definitions declare queue_wave_read'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_queue_wave_read_0124(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_queue_wave_read_0124(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_queue_wave_read_0124(jsonb);
END $$;
