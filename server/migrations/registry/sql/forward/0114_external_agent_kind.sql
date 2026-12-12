-- PostgreSQL NOT VALID checks require SQL DDL.
ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind CHECK (kind IN ('agent', 'bundle', 'embedding', 'external_agent', 'external_service', 'model', 'skill', 'source', 'tool', 'topology')) NOT VALID;
