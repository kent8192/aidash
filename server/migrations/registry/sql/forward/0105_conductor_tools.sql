-- PostgreSQL validation function DDL has no typed Reinhardt operation.
DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_descriptor_is_valid_before_conductor_0105(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'conductor tool contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_is_valid_before_conductor_0105(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'provider' IS DISTINCT FROM 'core.conductor@1' THEN RETURN public.aidash_descriptor_is_valid_before_conductor_0105(value); END IF;
 IF value->>'operation' IS NULL OR value->>'operation' NOT IN ('goal_propose', 'topology_check', 'topology_apply', 'work_handoff')
  OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
 RETURN public.aidash_descriptor_is_valid_before_conductor_0105(value || jsonb_build_object(
  'provider', 'core.duties@1',
  'operation', 'duty_create',
  'default_alias', 'duty_create'));
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
