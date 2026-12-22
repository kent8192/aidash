-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- Conductor 0.1.15 answers Conductor Requests with request_reply (ADR 0240),
-- a Conductor operation with the descriptor shape of the task plan read.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_request_reply_0129(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' = 'request_reply' THEN
  IF value->>'provider' IS DISTINCT FROM 'core.conductor@1'
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_request_reply_0129(value || '{"operation":"task_plan_read","default_alias":"task_plan_read"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_before_request_reply_0129(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
