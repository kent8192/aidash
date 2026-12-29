-- PostgreSQL NOT VALID checks and function bodies are DDL outside Reinhardt's typed operations.
-- Add the 'app' Registry kind, and allow core.apps@1 Configurator tools and the
-- data flows of Script tools (#1658, #1657 d7).
ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_check;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_model_enum_check;
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_check
 CHECK (kind IN ('agent', 'app', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool'));
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_model_enum_check
 CHECK (kind IN ('agent', 'app', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool'));
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind
 CHECK (kind IN ('agent', 'app', 'bundle', 'embedding', 'external_agent', 'external_service', 'model', 'playbook', 'skill', 'source', 'tool')) NOT VALID;

CREATE OR REPLACE FUNCTION public.aidash_lock_definition(p_id text, p_version text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.registry AS r
     WHERE r.tenant = owner_tenant AND r.id = p_id AND r.version = p_version
       AND r.kind IN ('agent', 'app', 'external_agent', 'model', 'tool', 'skill', 'embedding', 'bundle', 'source', 'external_service', 'playbook')
     FOR SHARE;
    RETURN FOUND;
END
$lock$;

DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_descriptor_before_apps_0140(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'app tool contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_apps_0140(');
 IF copied = original THEN RAISE EXCEPTION 'descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'provider' = 'core.apps@1' THEN
  IF value->>'operation' IS NULL
   OR value->>'operation' NOT IN ('app_find', 'app_request', 'app_place', 'app_scaffold', 'app_validate', 'app_register')
   OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN
   RETURN false;
  END IF;
  RETURN public.aidash_descriptor_before_apps_0140(value || jsonb_build_object(
   'provider', 'core.duties@1',
   'operation', 'duty_notify',
   'default_alias', 'duty_notify'
  ));
 END IF;
 IF value->>'operation' IN ('app_find', 'app_request', 'app_place', 'app_scaffold', 'app_validate', 'app_register') THEN
  RETURN false;
 END IF;
 -- A Script tool may declare what it sends past its Node (#1657 d7).
 IF value->>'provider' = 'integration.script@1' AND value->'transport' ? 'data_flows' THEN
  IF jsonb_typeof(value #> '{transport,data_flows}') IS DISTINCT FROM 'array' THEN
   RETURN false;
  END IF;
  RETURN public.aidash_descriptor_before_apps_0140(value #- '{transport,data_flows}');
 END IF;
 RETURN public.aidash_descriptor_before_apps_0140(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
