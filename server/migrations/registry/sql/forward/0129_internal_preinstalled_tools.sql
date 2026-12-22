-- PostgreSQL validation functions have no typed Reinhardt operation.
-- Reuse the core Memory descriptor guard for shape, transport and lifecycle.
DO $$
DECLARE original text; copied text;
BEGIN
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_memory_0129(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
 original := pg_get_functiondef('public.aidash_agent_bindings_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_agent_bindings_is_valid(', 'FUNCTION public.aidash_agent_before_memory_0129(');
 IF copied = original THEN RAISE EXCEPTION 'Agent contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'operation' IN ('memory_list', 'memory_grep', 'memory_read', 'memory_amend') THEN
  IF value->>'provider' IS DISTINCT FROM 'core.memory@1'
   OR value->>'tier' IS DISTINCT FROM 'preinstalled'
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
  RETURN public.aidash_descriptor_before_memory_0129(value ||
   '{"tier":"builtin","operation":"memory_recall","default_alias":"memory_recall"}'::jsonb);
 END IF;
 RETURN public.aidash_descriptor_before_memory_0129(value);
END $$;

CREATE OR REPLACE FUNCTION public.aidash_agent_bindings_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE removals jsonb;
BEGIN
 IF jsonb_typeof(value) IS DISTINCT FROM 'object' THEN RETURN false; END IF;
 IF value ? 'remove_default' AND jsonb_typeof(value->'remove_default') = 'array' THEN
  removals := value->'remove_default';
  IF (SELECT count(*) <> count(DISTINCT e) FROM jsonb_array_elements(removals) e) THEN RETURN false; END IF;
  -- Internal Memory groups and members may be removed like the earlier defaults;
  -- every other entry is still judged by the previous rules.
  value := jsonb_set(value, '{remove_default}', COALESCE((
   SELECT jsonb_agg(e ORDER BY o) FROM jsonb_array_elements(removals) WITH ORDINALITY AS r(e, o)
   WHERE NOT (jsonb_typeof(e) = 'string'
    AND e #>> '{}' IN ('memory_lookup','memory_edit','memory_list','memory_grep','memory_read','memory_amend'))), '[]'::jsonb));
 END IF;
 RETURN public.aidash_agent_before_memory_0129(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
