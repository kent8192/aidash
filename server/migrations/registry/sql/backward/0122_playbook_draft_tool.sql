-- Retain the validator while stored definitions still use the new operations.
-- The rollback guard reads tool declarations across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND metadata #>> '{config,operation}' = 'playbook_draft'
 ) THEN
  RAISE EXCEPTION 'registry 0122_playbook_draft_tool cannot be reversed: definitions declare Playbook tools'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_playbook_draft_0122(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_playbook_draft_0122(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_playbook_draft_0122(jsonb);
END $$;
