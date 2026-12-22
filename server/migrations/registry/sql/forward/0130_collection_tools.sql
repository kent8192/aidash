-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- Extend descriptor validation to allow core.collections@1 builtins (#1655).
DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_descriptor_before_collections_0130(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'collection tool contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_collections_0130(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'provider' = 'core.collections@1' THEN
  IF value->>'operation' IS NULL
   OR value->>'operation' NOT IN ('collection_create', 'collection_rule_set', 'record_query', 'record_write')
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN
   RETURN false;
  END IF;
  RETURN public.aidash_descriptor_before_collections_0130(value || jsonb_build_object(
   'provider', 'core.duties@1',
   'operation', 'duty_notify',
   'default_alias', 'duty_notify'
  ));
 END IF;
 IF value->>'operation' IN ('collection_create', 'collection_rule_set', 'record_query', 'record_write') THEN
  RETURN false;
 END IF;
 RETURN public.aidash_descriptor_before_collections_0130(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
