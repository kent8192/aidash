-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- Admit optional prompt_cache_ttl (auto | 5m | 1h | null) on Agent definitions (ADR 0267).
DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_agent_before_prompt_cache_ttl_0137(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'prompt_cache_ttl contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_agent_bindings_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_agent_bindings_is_valid(', 'FUNCTION public.aidash_agent_before_prompt_cache_ttl_0137(');
 IF copied = original THEN RAISE EXCEPTION 'Agent contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_agent_bindings_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF jsonb_typeof(value) IS DISTINCT FROM 'object' THEN RETURN false; END IF;
 IF value ? 'prompt_cache_ttl' THEN
  IF COALESCE(value->'prompt_cache_ttl', 'null'::jsonb) NOT IN ('null'::jsonb, '"auto"'::jsonb, '"5m"'::jsonb, '"1h"'::jsonb) THEN
   RETURN false;
  END IF;
  value := value - 'prompt_cache_ttl';
 END IF;
 RETURN public.aidash_agent_before_prompt_cache_ttl_0137(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
