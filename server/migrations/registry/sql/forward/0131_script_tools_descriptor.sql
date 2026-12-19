-- PostgreSQL function bodies are DDL outside Reinhardt's typed operations.
-- Extend descriptor validation to allow integration.script@1 tools (#1657).
DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_descriptor_before_scripts_0131(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'script tool descriptor backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_scripts_0131(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE transport jsonb;
BEGIN
 IF value->>'provider' = 'integration.script@1'
  OR value #>> '{transport,transport}' = 'script' THEN
  transport := value->'transport';
  IF value->>'provider' IS DISTINCT FROM 'integration.script@1'
   OR value->>'tier' IS DISTINCT FROM 'integration'
   OR value->>'operation' IS DISTINCT FROM 'invoke'
   OR COALESCE(value->'lifecycle', 'null'::jsonb) <> 'null'::jsonb
   OR jsonb_typeof(transport) IS DISTINCT FROM 'object'
   OR transport->>'transport' IS DISTINCT FROM 'script'
   OR (transport - ARRAY['transport','language','source','dependencies','declared_effects','replay','input_schema','output_schema','examples','bundled_app','image']::text[]) <> '{}'::jsonb
   OR jsonb_typeof(transport->'language') IS DISTINCT FROM 'string'
   OR transport->>'language' NOT IN ('python', 'shell', 'typescript')
   OR jsonb_typeof(transport->'source') IS DISTINCT FROM 'string'
   OR length(btrim(transport->>'source', U&'\0009\000A\000B\000C\000D\0020\0085\00A0\1680\2000\2001\2002\2003\2004\2005\2006\2007\2008\2009\200A\2028\2029\202F\205F\3000')) = 0
   OR jsonb_typeof(transport->'replay') IS DISTINCT FROM 'string'
   OR transport->>'replay' NOT IN ('read_only', 'idempotent', 'unsafe')
   OR jsonb_typeof(transport->'input_schema') IS DISTINCT FROM 'object'
   OR jsonb_typeof(transport->'output_schema') IS DISTINCT FROM 'object'
   OR jsonb_typeof(transport->'examples') IS DISTINCT FROM 'array'
   OR jsonb_array_length(transport->'examples') = 0
   OR (transport ? 'dependencies' AND jsonb_typeof(transport->'dependencies') IS DISTINCT FROM 'array')
   OR (transport ? 'declared_effects' AND jsonb_typeof(transport->'declared_effects') IS DISTINCT FROM 'array')
   OR (COALESCE(transport->'bundled_app', 'null'::jsonb) <> 'null'::jsonb
       AND (jsonb_typeof(transport->'bundled_app') IS DISTINCT FROM 'object'
            OR jsonb_typeof(transport #> '{bundled_app,id}') IS DISTINCT FROM 'string'
            OR jsonb_typeof(transport #> '{bundled_app,version}') IS DISTINCT FROM 'string'))
   OR (COALESCE(transport->'image', 'null'::jsonb) <> 'null'::jsonb
       AND jsonb_typeof(transport->'image') IS DISTINCT FROM 'string') THEN
   RETURN false;
  END IF;
  RETURN public.aidash_descriptor_before_scripts_0131(value || jsonb_build_object(
   'provider', 'integration.http@1',
   'operation', 'invoke',
   'tier', 'integration',
   'transport', jsonb_build_object(
    'transport', 'http',
    'endpoint', 'https://example.invalid/',
    'replay', 'read_only'
   )
  ));
 END IF;
 RETURN public.aidash_descriptor_before_scripts_0131(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
