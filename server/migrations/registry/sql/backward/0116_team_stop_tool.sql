-- Retain the validator while stored definitions still use the new operation.
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(SELECT 1 FROM registry WHERE kind = 'tool' AND metadata #>> '{config,operation}' = 'team_stop') THEN
  RAISE EXCEPTION 'registry 0116_team_stop_tool cannot be reversed: definitions declare team_stop'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_team_stop_0116(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_team_stop_0116(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_team_stop_0116(jsonb);
END $$;
