-- PostgreSQL NOT VALID checks and function bodies require SQL DDL.
DO $$ BEGIN IF EXISTS (SELECT FROM public.registry WHERE kind='topology' OR (kind='tool' AND metadata #>> '{config,operation}'='topology_search')) THEN RAISE EXCEPTION 'saved Topology definitions are in use'; END IF; END $$;
ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind CHECK (kind IN ('agent', 'bundle', 'embedding', 'external_service', 'model', 'skill', 'source', 'tool')) NOT VALID;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF value->>'provider' IS DISTINCT FROM 'core.conductor@1' THEN RETURN public.aidash_descriptor_is_valid_before_conductor_0105(value); END IF;
 IF value->>'operation' IS NULL OR value->>'operation' NOT IN ('goal_propose', 'topology_check', 'topology_apply', 'work_handoff')
  OR value->>'default_alias' IS DISTINCT FROM value->>'operation' THEN RETURN false; END IF;
 RETURN public.aidash_descriptor_is_valid_before_conductor_0105(value || jsonb_build_object(
  'provider', 'core.duties@1',
  'operation', 'duty_create',
  'default_alias', 'duty_create'));
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
