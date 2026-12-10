-- Retain the validator while a stored definition still uses this provider operation.
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(SELECT 1 FROM registry WHERE kind = 'tool' AND metadata #>> '{config,operation}' = 'task_outcome') THEN
  RAISE EXCEPTION 'registry 0105_task_outcome_tool cannot be reversed: definitions declare task_outcome'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_outcome_0105(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_outcome_0105(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_outcome_0105(jsonb);
END $$;
