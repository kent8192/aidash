-- Extend the descriptor validator with the sandboxed External Agent tool.
-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_external_agent_0118(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' = 'external_agent_delegate' THEN
  IF value->>'provider' IS DISTINCT FROM 'core.external_agent@1' THEN RETURN false; END IF;
  -- Reuse the shape checks for a sandboxed operation without a transport or lifecycle.
  RETURN public.aidash_descriptor_before_external_agent_0118(
   value || '{"provider":"core.egress@1","operation":"outbound_get"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_before_external_agent_0118(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
