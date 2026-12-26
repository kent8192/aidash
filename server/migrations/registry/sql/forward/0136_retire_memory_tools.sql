-- A one-time data rewrite kept as SQL. Reinhardt Query has no set-returning
-- function in FROM and no ordered aggregate, which keep the order of Bindings.
-- An Agent that removed a legacy tool keeps that choice for its successor
-- (ADR 0241): recall and reflect become Memory Lookup, mutate becomes Memory
-- Edit. A Binding to a legacy tool goes, because nothing can run it. The Conductor removed
-- the legacy tools and still reads the shared scopes, so there the names just go.
SET LOCAL aidash.scope = 'deployment';

CREATE FUNCTION pg_temp.aidash_retire_memory_tools(entry jsonb) RETURNS jsonb
LANGUAGE sql IMMUTABLE STRICT AS $$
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
     )) ELSE '{}'::jsonb END)
$$;

-- An Agent installed from the Marketplace is rewritten like any other.
ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry SET metadata = pg_temp.aidash_retire_memory_tools(metadata)
WHERE kind = 'agent' AND jsonb_typeof(metadata->'config') = 'object'
 AND metadata IS DISTINCT FROM pg_temp.aidash_retire_memory_tools(metadata);
ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry_requests SET request = pg_temp.aidash_retire_memory_tools(request)
WHERE request->>'kind' = 'agent' AND jsonb_typeof(request->'config') = 'object'
 AND request IS DISTINCT FROM pg_temp.aidash_retire_memory_tools(request);
UPDATE public.agent_drafts SET entry = pg_temp.aidash_retire_memory_tools(entry)
WHERE jsonb_typeof(entry->'config') = 'object'
 AND entry IS DISTINCT FROM pg_temp.aidash_retire_memory_tools(entry);

-- A temporary function lives as long as the session, which may apply this again.
DROP FUNCTION pg_temp.aidash_retire_memory_tools(jsonb);
