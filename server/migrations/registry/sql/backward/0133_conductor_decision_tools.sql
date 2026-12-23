-- Retain the validator while stored definitions still use the Conductor decisions of ADR 0253.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND metadata #>> '{config,operation}' IN ('taint_confirm', 'taint_waive', 'pilot_decide')
 ) THEN
  RAISE EXCEPTION 'registry 0133_conductor_decision_tools cannot be reversed: definitions declare Conductor decisions'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_conductor_decisions_0133(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_conductor_decisions_0133(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_conductor_decisions_0133(jsonb);
END $$;
