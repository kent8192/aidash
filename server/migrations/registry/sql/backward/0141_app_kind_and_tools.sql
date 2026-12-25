-- Retain the app kind and tool validator while stored definitions still use them.
-- The rollback guard reads definitions across all Tenants.
SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS(
  SELECT 1 FROM public.registry
  WHERE kind = 'app'
 ) THEN
  RAISE EXCEPTION 'registry 0141_app_kind_and_tools cannot be reversed: definitions use kind app'
   USING ERRCODE = '55000';
 END IF;
 IF EXISTS(
  SELECT 1 FROM public.registry
  WHERE kind = 'tool'
    AND (
     metadata #>> '{config,provider}' = 'core.apps@1'
     OR metadata #>> '{config,operation}' IN ('app_find', 'app_request', 'app_place', 'app_scaffold', 'app_validate', 'app_register')
    )
 ) THEN
  RAISE EXCEPTION 'registry 0141_app_kind_and_tools cannot be reversed: definitions declare app tools'
   USING ERRCODE = '55000';
 END IF;
 IF EXISTS(
  SELECT 1 FROM public.registry
  WHERE kind = 'tool' AND metadata #> '{config,transport}' ? 'data_flows'
 ) THEN
  RAISE EXCEPTION 'registry 0141_app_kind_and_tools cannot be reversed: definitions declare data flows'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_apps_0140(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_apps_0140(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_apps_0140(jsonb);
END $$;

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
       AND r.kind IN ('agent', 'external_agent', 'model', 'tool', 'skill', 'embedding', 'bundle', 'source', 'external_service', 'playbook')
     FOR SHARE;
    RETURN FOUND;
END
$lock$;

ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_check;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_model_enum_check;
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool'));
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_model_enum_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool'));
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind
 CHECK (kind IN ('agent', 'bundle', 'embedding', 'external_agent', 'external_service', 'model', 'playbook', 'skill', 'source', 'tool')) NOT VALID;
