-- Keep the previous validator callable by the CHECK and its other callers.
DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_descriptor_is_valid_before_preinstalled_0109(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'preinstalled integration contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_is_valid_before_preinstalled_0109(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'tier' = 'preinstalled' AND value->>'provider' IN ('integration.mcp@1', 'integration.http@1') THEN
  RETURN public.aidash_descriptor_is_valid_before_preinstalled_0109(value || '{"tier":"integration"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_is_valid_before_preinstalled_0109(value);
END $$;
