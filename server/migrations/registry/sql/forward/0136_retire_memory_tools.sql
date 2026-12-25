-- A one-time data rewrite kept as SQL. Reinhardt Query has no set-returning
-- function in FROM and no ordered aggregate, which keep the order of Bindings.
-- An Agent that removed a legacy tool keeps that choice for its successor
-- (ADR 0241): recall and reflect become Memory Lookup, mutate becomes Memory
-- Edit. A Binding to a legacy tool or retired non-Built-in Memory Provider goes,
-- while conversation/semantic automatic-context bindings (which carry
-- `schema_version`) and Built-in Memory (`aidash.memory@1.0.0`) stay. The
-- Conductor removed the legacy tools and still reads the shared scopes, so
-- there the names just go.
SET LOCAL aidash.scope = 'deployment';

CREATE FUNCTION pg_temp.aidash_retire_memory_tools(row_tenant text, entry jsonb) RETURNS jsonb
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
  ELSE entry
 END
 FROM rewritten
$$;

-- An Agent installed from the Marketplace is rewritten like any other.
ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry SET metadata = pg_temp.aidash_retire_memory_tools(tenant, metadata)
WHERE kind = 'agent' AND jsonb_typeof(metadata->'config') = 'object'
 AND metadata IS DISTINCT FROM pg_temp.aidash_retire_memory_tools(tenant, metadata);
ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry_requests SET request = pg_temp.aidash_retire_memory_tools(tenant, request)
WHERE request->>'kind' = 'agent' AND jsonb_typeof(request->'config') = 'object'
 AND request IS DISTINCT FROM pg_temp.aidash_retire_memory_tools(tenant, request);
UPDATE public.agent_drafts SET entry = pg_temp.aidash_retire_memory_tools(tenant, entry)
WHERE jsonb_typeof(entry->'config') = 'object'
 AND entry IS DISTINCT FROM pg_temp.aidash_retire_memory_tools(tenant, entry);

-- A temporary function lives as long as the session, which may apply this again.
DROP FUNCTION pg_temp.aidash_retire_memory_tools(text, jsonb);
