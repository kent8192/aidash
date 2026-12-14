DROP FUNCTION pg_temp.aidash_convert_team(jsonb);
-- 3. Keep only the former kind.
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_check;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_model_enum_check;
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'reranker', 'skill', 'source', 'tokenizer', 'tool', 'topology'));
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_model_enum_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'reranker', 'skill', 'source', 'tokenizer', 'tool', 'topology'));
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind
 CHECK (kind IN ('agent', 'bundle', 'embedding', 'external_agent', 'external_service', 'model', 'skill', 'source', 'tool', 'topology')) NOT VALID;
