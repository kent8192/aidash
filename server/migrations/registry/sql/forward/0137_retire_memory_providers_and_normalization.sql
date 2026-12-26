-- Idempotent follow-up to registry/0136_retire_memory_tools (#1981, ADR 0241).
-- Remove retired non-Built-in Memory Provider bindings while keeping
-- conversation/semantic automatic-context bindings (which carry
-- `schema_version`) and Built-in Memory (`aidash.memory@1.0.0`), and clear
-- stale `binding_normalization` metadata on rewritten Agents (including Agents
-- whose retired tools were removed earlier by 0136).
SET LOCAL aidash.scope = 'deployment';

CREATE FUNCTION pg_temp.aidash_retire_memory_providers(row_tenant text, entry jsonb) RETURNS jsonb
LANGUAGE sql STABLE STRICT AS $$
 WITH rewritten AS (
  SELECT jsonb_set(entry, '{config}', (entry->'config')
   || CASE WHEN jsonb_typeof(entry #> '{config,remove_default}') = 'array' THEN jsonb_build_object('remove_default', (
       SELECT COALESCE(jsonb_agg(name ORDER BY ordinal), '[]'::jsonb) FROM (
        SELECT name, min(ordinal) AS ordinal FROM (
         SELECT CASE item #>> '{}'
           WHEN 'memory_recall' THEN '"memory_lookup"'::jsonb
           WHEN 'memory_reflect' THEN '"memory_lookup"'::jsonb
           WHEN 'memory_mutate' THEN '"memory_edit"'::jsonb
           ELSE item END AS name, ordinal
         FROM jsonb_array_elements(entry #> '{config,remove_default}') WITH ORDINALITY AS removals(item, ordinal)
         WHERE entry->>'id' IS DISTINCT FROM 'aidash.conductor'
          OR item #>> '{}' NOT IN ('memory_recall', 'memory_reflect', 'memory_mutate')
        ) AS renamed GROUP BY name
       ) AS kept
      )) ELSE '{}'::jsonb END
   || CASE WHEN jsonb_typeof(entry #> '{config,bindings}') = 'array' THEN jsonb_build_object('bindings', (
       SELECT COALESCE(jsonb_agg(binding ORDER BY ordinal), '[]'::jsonb)
       FROM jsonb_array_elements(entry #> '{config,bindings}') WITH ORDINALITY AS bindings(binding, ordinal)
       WHERE COALESCE(binding #>> '{target,id}', '') NOT IN ('aidash.memory_mutate', 'aidash.memory_recall',
        'aidash.memory_reflect', 'aidash.memory_repl', 'aidash.memory_semantic_search')
        AND NOT (
         binding->>'kind' = 'memory'
         AND NOT (
          COALESCE(binding #>> '{target,id}', '') = 'aidash.memory'
          AND COALESCE(binding #>> '{target,version}', '') = '1.0.0'
         )
         AND EXISTS (
          SELECT 1 FROM public.registry AS def
          WHERE def.tenant = row_tenant
           AND def.kind = 'memory'
           AND def.id = binding #>> '{target,id}'
           AND (binding #>> '{target,version}' IS NULL OR def.version = binding #>> '{target,version}')
           AND NOT (jsonb_typeof(def.metadata->'config') = 'object' AND def.metadata->'config' ? 'schema_version')
         )
        )
      )) ELSE '{}'::jsonb END) AS val
 )
 SELECT CASE
  WHEN val IS DISTINCT FROM entry THEN val - 'binding_normalization'
  WHEN entry ? 'binding_normalization' AND (
   (jsonb_typeof(entry #> '{config,remove_default}') = 'array'
    AND (entry #> '{config,remove_default}') ?| ARRAY['memory_lookup', 'memory_edit'])
   OR EXISTS (
    SELECT 1
    FROM jsonb_array_elements(
     CASE WHEN jsonb_typeof(entry #> '{binding_normalization,bindings}') = 'array'
      THEN entry #> '{binding_normalization,bindings}' ELSE '[]'::jsonb END
    ) AS norm(item)
    WHERE COALESCE(item #>> '{identity,id}', item #>> '{target,id}', '') IN (
     'aidash.memory_mutate', 'aidash.memory_recall', 'aidash.memory_reflect',
     'aidash.memory_repl', 'aidash.memory_semantic_search'
    )
   )
  ) THEN val - 'binding_normalization'
  ELSE entry
 END
 FROM rewritten
$$;

ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry SET metadata = pg_temp.aidash_retire_memory_providers(tenant, metadata)
WHERE kind = 'agent' AND jsonb_typeof(metadata->'config') = 'object'
 AND metadata IS DISTINCT FROM pg_temp.aidash_retire_memory_providers(tenant, metadata);
ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry_requests SET request = pg_temp.aidash_retire_memory_providers(tenant, request)
WHERE request->>'kind' = 'agent' AND jsonb_typeof(request->'config') = 'object'
 AND request IS DISTINCT FROM pg_temp.aidash_retire_memory_providers(tenant, request);
UPDATE public.agent_drafts SET entry = pg_temp.aidash_retire_memory_providers(tenant, entry)
WHERE jsonb_typeof(entry->'config') = 'object'
 AND entry IS DISTINCT FROM pg_temp.aidash_retire_memory_providers(tenant, entry);

DROP FUNCTION pg_temp.aidash_retire_memory_providers(text, jsonb);
