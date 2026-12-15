-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- External Agent delegation (#1321) declares a sandboxed host operation on the
-- core.external_agent provider, so the deployed descriptor validator must
-- accept it before the binary seeds its declaration. Apart from its own
-- provider and alias it has the shape of outbound_get: sandboxed, no lifecycle.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_external_agent_0110(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' = 'external_agent_delegate' THEN
  IF value->>'provider' IS DISTINCT FROM 'core.external_agent@1'
   OR value->>'tier' IS DISTINCT FROM 'sandboxed'
   OR value->>'default_alias' IS DISTINCT FROM 'external_agent_delegate' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_external_agent_0110(
   value || jsonb_build_object('operation', 'outbound_get', 'provider', 'core.egress@1', 'default_alias', 'outbound_get'));
 END IF;
 RETURN public.aidash_descriptor_before_external_agent_0110(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
