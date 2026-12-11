-- Saved Topology definitions become one-Task Playbooks (ADR 0205, #1497).
-- `Playbook::from_topology` builds exactly this shape: Task `main`, every
-- Participant a filled seat, and a Work Queue declaration without the source
-- a requester supplies at start. The kind checks must allow both kinds while
-- the rows change, and the JSONB construction is outside Reinhardt Query, so
-- the whole physical change is SQL. The model enum is recorded by
-- registry/0120_playbooks_state.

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
SET kind = 'playbook',
    metadata = jsonb_set(
        jsonb_set(metadata, '{kind}', to_jsonb('playbook'::text)),
        '{config}',
        jsonb_build_object(
            'description', COALESCE(
                NULLIF(left(metadata #>> '{description,en}', 4000), ''),
                metadata #>> '{config,why_entry_exit}'
            ),
            'tasks', jsonb_build_array(
                jsonb_build_object(
                    'id', 'main',
                    'deliverable', COALESCE(
                        NULLIF(metadata #>> '{description,en}', ''),
                        metadata #>> '{config,why_entry_exit}'
                    ),
                    'completion_criteria', metadata #>> '{config,why_entry_exit}',
                    'topology', jsonb_build_object(
                        'participants', (
                            SELECT COALESCE(jsonb_agg(
                                (p - 'agent' - 'external_agent' - 'person' - 'node')
                                || jsonb_build_object(
                                    'kind', CASE
                                        WHEN p ? 'agent' THEN 'agent'
                                        WHEN p ? 'external_agent' THEN 'external_agent'
                                        WHEN p ? 'person' THEN 'person'
                                        ELSE 'node'
                                    END,
                                    'ref', CASE
                                        WHEN p ? 'agent' THEN p -> 'agent'
                                        WHEN p ? 'external_agent' THEN p -> 'external_agent'
                                        WHEN p ? 'person' THEN p -> 'person'
                                        ELSE p -> 'node'
                                    END
                                )
                                ORDER BY ordinality
                            ), '[]'::jsonb)
                            FROM jsonb_array_elements(metadata #> '{config,participants}')
                                WITH ORDINALITY AS t(p, ordinality)
                        ),
                        'shape', metadata #> '{config,shape}',
                        'threads', metadata #> '{config,threads}',
                        'entry_points', metadata #> '{config,entry_points}',
                        'exit_points', metadata #> '{config,exit_points}',
                        'why_entry_exit', metadata #>> '{config,why_entry_exit}',
                        'load_balancing', (
                            SELECT COALESCE(jsonb_agg(
                                CASE
                                    WHEN e ? 'scaling' THEN
                                        CASE
                                            WHEN (e -> 'scaling') - 'max_concurrency' - 'why_limit'
                                                = '{}'::jsonb
                                                THEN (e - 'source') - 'scaling'
                                            ELSE (e - 'source') || jsonb_build_object(
                                                'scaling',
                                                (e -> 'scaling') - 'max_concurrency' - 'why_limit'
                                            )
                                        END
                                    ELSE e - 'source'
                                END
                                ORDER BY ordinality
                            ), '[]'::jsonb)
                            FROM jsonb_array_elements(
                                COALESCE(metadata #> '{config,load_balancing}', '[]'::jsonb)
                            ) WITH ORDINALITY AS t(e, ordinality)
                        )
                    )
                )
            )
        )
    )
WHERE kind = 'topology';

-- 3. Keep only the new kind.
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_check;
ALTER TABLE public.registry DROP CONSTRAINT registry_kind_model_enum_check;
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool'));
ALTER TABLE public.registry ADD CONSTRAINT registry_kind_model_enum_check
 CHECK (kind IN ('agent', 'bundle', 'cluster', 'decider', 'embedding', 'external_agent', 'external_service', 'memory', 'model', 'node', 'playbook', 'reranker', 'skill', 'source', 'tokenizer', 'tool'));
ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind
 CHECK (kind IN ('agent', 'bundle', 'embedding', 'external_agent', 'external_service', 'model', 'playbook', 'skill', 'source', 'tool')) NOT VALID;
