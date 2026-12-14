-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- Extend descriptor validation to allow event_emit and event_cancel on core.duties@1.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_event_emit_0124(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' IN ('event_emit', 'event_cancel') THEN
  IF value->>'provider' IS DISTINCT FROM 'core.duties@1'
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_event_emit_0124(value || '{"operation":"duty_notify","default_alias":"duty_notify"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_before_event_emit_0124(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
