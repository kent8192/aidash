-- Retires deferred exposure byte budgets (metadata_bytes, schema_bytes,
-- skill_bytes) and capability_unload (ADR 0272, #2299). PostgreSQL function
-- bodies and JSONB array rewrites with ordinality have no typed Reinhardt
-- operations.
SET LOCAL aidash.scope = 'deployment';

CREATE FUNCTION pg_temp.aidash_retire_exposure_config_0138(config jsonb, repin_v1 boolean) RETURNS jsonb
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF jsonb_typeof(config) IS DISTINCT FROM 'object' THEN RETURN config; END IF;
 IF jsonb_typeof(config->'exposure') = 'object'
  AND config #>> '{exposure,version}' = 'deferred@1' THEN
  config := jsonb_set(
   config,
   '{exposure}',
   (config->'exposure') - ARRAY['metadata_bytes', 'schema_bytes', 'skill_bytes']
  );
 END IF;
 IF jsonb_typeof(config->'bindings') = 'array' THEN
  config := jsonb_set(
   config,
   '{bindings}',
   COALESCE((
    SELECT jsonb_agg(
     CASE
      WHEN repin_v1
       AND COALESCE(binding #>> '{target,id}', '') IN ('aidash.capability_describe', 'aidash.capability_load')
       AND COALESCE(binding #>> '{target,version}', '') = '1.0.0'
      THEN jsonb_set(binding, '{target,version}', '"1.1.0"'::jsonb)
      ELSE binding
     END
     ORDER BY ordinal
    )
    FROM jsonb_array_elements(config->'bindings') WITH ORDINALITY AS bindings(binding, ordinal)
    WHERE COALESCE(binding #>> '{target,id}', '') <> 'aidash.capability_unload'
   ), '[]'::jsonb)
  );
 END IF;
 RETURN config;
END $$;

CREATE FUNCTION pg_temp.aidash_retire_exposure_budgets_0138(entry jsonb, repin_v1 boolean) RETURNS jsonb
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE config jsonb; rewritten jsonb;
BEGIN
 IF jsonb_typeof(entry) IS DISTINCT FROM 'object'
  OR jsonb_typeof(entry->'config') IS DISTINCT FROM 'object' THEN
  RETURN entry;
 END IF;
 config := pg_temp.aidash_retire_exposure_config_0138(entry->'config', repin_v1);
 rewritten := jsonb_set(entry, '{config}', config);
 IF rewritten IS DISTINCT FROM entry
  OR jsonb_path_exists(
   rewritten,
   'lax $.binding_normalization.bindings[*].binding.target ? (@.id == "aidash.capability_unload")'
  ) THEN
  rewritten := rewritten - 'binding_normalization';
 END IF;
 RETURN rewritten;
END $$;

-- An Agent installed from the Marketplace is rewritten like any other.
ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence;
-- The signed dependency only carries a digest. Keep its exact original
-- definition on the same tenant-scoped row. Installed copies already have
-- their immutable Marketplace revision.
UPDATE public.registry SET
 pre_0138_metadata = CASE WHEN metadata->>'installation' IS NULL THEN metadata END,
 metadata = pg_temp.aidash_retire_exposure_budgets_0138(metadata, false)
WHERE kind = 'agent' AND jsonb_typeof(metadata->'config') = 'object'
 AND metadata IS DISTINCT FROM pg_temp.aidash_retire_exposure_budgets_0138(metadata, false);
ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry_requests SET request = pg_temp.aidash_retire_exposure_budgets_0138(request, false)
WHERE request->>'kind' = 'agent' AND jsonb_typeof(request->'config') = 'object'
 AND request IS DISTINCT FROM pg_temp.aidash_retire_exposure_budgets_0138(request, false);
-- Workbench drafts are mutable future registration inputs, not immutable Run snapshots,
-- so re-pin explicit 1.0.0 exposure tool bindings to 1.1.0 just like generation templates.
UPDATE public.agent_drafts SET entry = pg_temp.aidash_retire_exposure_budgets_0138(entry, true)
WHERE jsonb_typeof(entry->'config') = 'object'
 AND entry IS DISTINCT FROM pg_temp.aidash_retire_exposure_budgets_0138(entry, true);

-- Generation policies, their immutable revision history, and queued generation
-- requests store complete Agent Entries (including optional binding_normalization)
-- that produce fresh Agents under current registration rules, so rewrite at
-- Entry level and re-pin explicit 1.0.0 exposure tool bindings to 1.1.0.
DO $$
BEGIN
 IF to_regclass('public.generation_policies') IS NOT NULL THEN
  UPDATE public.generation_policies
  SET spec = jsonb_set(
   spec,
   '{template}',
   pg_temp.aidash_retire_exposure_budgets_0138(spec->'template', true)
  )
  WHERE jsonb_typeof(spec->'template') = 'object'
   AND jsonb_typeof(spec#>'{template,config}') = 'object'
   AND (spec->'template') IS DISTINCT FROM pg_temp.aidash_retire_exposure_budgets_0138(spec->'template', true);
 END IF;
 IF to_regclass('public.generation_policy_history') IS NOT NULL THEN
  UPDATE public.generation_policy_history
  SET spec = jsonb_set(
   spec,
   '{template}',
   pg_temp.aidash_retire_exposure_budgets_0138(spec->'template', true)
  )
  WHERE jsonb_typeof(spec->'template') = 'object'
   AND jsonb_typeof(spec#>'{template,config}') = 'object'
   AND (spec->'template') IS DISTINCT FROM pg_temp.aidash_retire_exposure_budgets_0138(spec->'template', true);
 END IF;
 IF to_regclass('public.generation_requests') IS NOT NULL THEN
  UPDATE public.generation_requests
  SET definition = pg_temp.aidash_retire_exposure_budgets_0138(definition, true)
  WHERE definition->>'kind' = 'agent' AND jsonb_typeof(definition->'config') = 'object'
   AND definition IS DISTINCT FROM pg_temp.aidash_retire_exposure_budgets_0138(definition, true);
 END IF;
END $$;

DROP FUNCTION pg_temp.aidash_retire_exposure_budgets_0138(jsonb, boolean);
DROP FUNCTION pg_temp.aidash_retire_exposure_config_0138(jsonb, boolean);

DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_agent_before_exposure_retire_0138(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'Agent contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_agent_bindings_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_agent_bindings_is_valid(', 'FUNCTION public.aidash_agent_before_exposure_retire_0138(');
 IF copied = original THEN RAISE EXCEPTION 'Agent contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_agent_bindings_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF jsonb_typeof(value) IS DISTINCT FROM 'object' THEN RETURN false; END IF;
 IF jsonb_typeof(value->'exposure') = 'object'
  AND value #>> '{exposure,version}' = 'deferred@1'
  AND (value->'exposure') - 'version' <> '{}'::jsonb THEN
  RETURN false;
 END IF;
 RETURN public.aidash_agent_before_exposure_retire_0138(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
