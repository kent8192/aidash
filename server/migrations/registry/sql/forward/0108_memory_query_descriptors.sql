-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- The two Built-in Memory query tools (#1205) use the core.memory provider
-- exactly as memory_recall does, so the deployed descriptor validator must
-- accept them before the new binary seeds their declarations.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_memory_queries_0108(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' IN ('memory_repl', 'memory_semantic_search') THEN
  IF value->>'provider' IS DISTINCT FROM 'core.memory@1'
   OR value->>'tier' IS DISTINCT FROM 'builtin'
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_memory_queries_0108(
   value || jsonb_build_object('operation', 'memory_recall', 'default_alias', 'memory_recall'));
 END IF;
 RETURN public.aidash_descriptor_before_memory_queries_0108(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
