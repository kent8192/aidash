-- ADR 0268. Preserve the previous PostgreSQL validators and their dependencies.
-- Reinhardt cannot define PL/pgSQL functions or ordered JSON array rewrites.
SET LOCAL aidash.scope = 'deployment';
CREATE FUNCTION pg_temp.retire_skill_removals(entry jsonb) RETURNS jsonb
LANGUAGE sql IMMUTABLE STRICT AS $$
 SELECT jsonb_set(entry, '{config,remove_default}',
  (entry #> '{config,remove_default}') - ARRAY['skill_list','skill_load','skill_read'])
$$;
ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry SET metadata = pg_temp.retire_skill_removals(metadata)
WHERE kind = 'agent' AND jsonb_typeof(metadata #> '{config,remove_default}') = 'array'
 AND metadata #> '{config,remove_default}' ?| ARRAY['skill_list','skill_load','skill_read'];
ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry_requests SET request = pg_temp.retire_skill_removals(request)
WHERE request->>'kind' = 'agent' AND jsonb_typeof(request #> '{config,remove_default}') = 'array'
 AND request #> '{config,remove_default}' ?| ARRAY['skill_list','skill_load','skill_read'];
UPDATE public.agent_drafts SET entry = pg_temp.retire_skill_removals(entry)
WHERE jsonb_typeof(entry #> '{config,remove_default}') = 'array'
 AND entry #> '{config,remove_default}' ?| ARRAY['skill_list','skill_load','skill_read'];
DROP FUNCTION pg_temp.retire_skill_removals(jsonb);

DO $$
BEGIN
 EXECUTE replace(pg_get_functiondef('public.aidash_agent_bindings_is_valid(jsonb)'::regprocedure),
  'FUNCTION public.aidash_agent_bindings_is_valid(', 'FUNCTION public.aidash_agent_bindings_before_deferred_0145(');
END $$;
CREATE OR REPLACE FUNCTION public.aidash_agent_bindings_is_valid(value jsonb) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT AS $$
 SELECT COALESCE(value #>> '{exposure,version}' = 'deferred@1', false)
 AND (COALESCE(value->>'instructions','') ~ '[^[:space:]]'
      OR value->'bindings' @> '[{"kind":"skill","exposure":"eager"}]'::jsonb IS TRUE)
 AND NOT COALESCE(value->'remove_default' ?| ARRAY['skill_list','skill_load','skill_read'], false)
 AND public.aidash_agent_bindings_before_deferred_0145(value)
$$;

DO $$
BEGIN
 EXECUTE replace(pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure),
  'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_deferred_0145(');
END $$;
CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT AS $$
 SELECT (value ? 'transport' OR value->>'operation' NOT IN ('skill_list','skill_load','skill_read'))
 AND public.aidash_descriptor_before_deferred_0145(value)
$$;
