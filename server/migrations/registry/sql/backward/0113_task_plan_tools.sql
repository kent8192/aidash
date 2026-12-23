-- Retain the validator while stored definitions still use the new operations.
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(SELECT 1 FROM registry WHERE kind = 'tool' AND metadata #>> '{config,operation}' IN
    ('task_plan_read', 'task_plan_apply', 'task_plan_confirm', 'task_plan_reject', 'task_plan_observe')) THEN
  RAISE EXCEPTION 'registry 0113_task_plan_tools cannot be reversed: definitions declare Task Plan operations'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_task_plan_0110(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_task_plan_0110(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_task_plan_0110(jsonb);
END $$;
