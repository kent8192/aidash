-- PostgreSQL NOT VALID checks require SQL DDL.
DO $$ BEGIN IF EXISTS (SELECT FROM public.registry WHERE kind='external_agent') THEN RAISE EXCEPTION 'external_agent definitions are in use'; END IF; END $$;
ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind CHECK (kind IN ('agent', 'bundle', 'embedding', 'external_service', 'model', 'skill', 'source', 'tool', 'topology')) NOT VALID;
