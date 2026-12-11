-- One-Task Playbooks become saved Topologies again (ADR 0205, #1497).
-- A Playbook with several Tasks, an Open Seat, or a seat kind a saved Topology
-- cannot express (an `any` seat) has no Topology form, so rollback refuses
-- while one exists. A seat's description, instruction and harness are not part
-- of a Topology and are lost.
-- The rows belong to every Tenant, so the rewrite opens Deployment Scope.
SET LOCAL aidash.scope = 'deployment';
DO $$
BEGIN
    IF EXISTS (
        SELECT FROM public.registry
        WHERE kind = 'playbook'
          AND (
              jsonb_array_length(COALESCE(metadata #> '{config,tasks}', '[]'::jsonb)) <> 1
              OR jsonb_array_length(COALESCE(metadata #> '{config,tasks,0,topology,participants}', '[]'::jsonb)) = 0
              OR EXISTS (
                  SELECT FROM jsonb_array_elements(
                      metadata #> '{config,tasks,0,topology,participants}'
                  ) AS seat
                  WHERE seat ->> 'kind' NOT IN ('agent', 'external_agent', 'person', 'node')
                     OR NOT (seat ? 'ref')
              )
          )
    ) THEN
        RAISE EXCEPTION 'a Playbook other than one Task of filled seats cannot become a saved Topology';
    END IF;
END $$;

-- 1. Allow both kinds for the rewrite.
ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_check;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_model_enum_check;
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool', 'topology')) NOT VALID;
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_model_enum_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool', 'topology')) NOT VALID;

-- 2. Rewrite the definitions.
UPDATE public.registry
SET kind = 'topology',
    metadata = jsonb_set(
        jsonb_set(metadata, '{kind}', to_jsonb('topology'::text)),
        '{config}',
        jsonb_set(
            metadata #> '{config,tasks,0,topology}',
            '{participants}',
            (
                SELECT jsonb_agg(
                    (seat - 'kind' - 'ref' - 'harness' - 'description' - 'instruction')
                    || jsonb_build_object(seat ->> 'kind', seat -> 'ref')
                    ORDER BY ordinality
                )
                FROM jsonb_array_elements(
                    metadata #> '{config,tasks,0,topology,participants}'
                ) WITH ORDINALITY AS t(seat, ordinality)
            )
        )
    )
WHERE kind = 'playbook';

-- 3. Keep only the former kind.
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_check;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_model_enum_check;
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'reranker', 'skill', 'source', 'tokenizer', 'tool', 'topology'));
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_model_enum_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'reranker', 'skill', 'source', 'tokenizer', 'tool', 'topology'));
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind
 CHECK (kind IN ('agent', 'bundle', 'embedding', 'external_agent', 'external_service', 'model', 'skill', 'source', 'tool', 'topology')) NOT VALID;
