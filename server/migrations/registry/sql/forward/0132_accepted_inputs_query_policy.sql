SET LOCAL aidash.scope = 'deployment';
-- DDL only: a Context Source declaration must name the current Query Policy
-- (ADR 0249). The body is 0045's without `task-inputs@1` and without the choice
-- to omit `query`. PostgreSQL function bodies have no typed migration operation.
--
-- Stored declarations are not rewritten: a Run Binding snapshot keeps a digest
-- of each pinned definition that SQL cannot recompute. The migration refuses
-- instead, before any DDL, while anything still uses the retired policy. A stored
-- declaration that omits `query` is included: before this release an omission
-- meant `task-inputs@1`, and registration now always writes the policy. A
-- package is a submission, so only one that names the policy is refused.
-- Built-in Memory is exempt: Runs pin the bytes of the release that admitted
-- them, and Rust still recognizes those exact bytes.
DO $$
BEGIN
 IF EXISTS(SELECT 1 FROM registry WHERE kind IN ('source','memory')
  AND jsonb_typeof(metadata #> '{config,context_source}') = 'object'
  AND COALESCE(metadata #>> '{config,context_source,query}','task-inputs@1') = 'task-inputs@1') THEN
  RAISE EXCEPTION 'registry 0132_accepted_inputs_query_policy cannot be applied: definitions use task-inputs@1, by name or by omitting query'
   USING ERRCODE = '55000', HINT = 'This Query Policy was retired (#2135). Delete those definitions before upgrading, and register them again under a new version afterwards.';
 END IF;
 -- Nest each query so PostgreSQL does not plan it when the table is absent.
 IF to_regclass('public.marketplace_versions') IS NOT NULL THEN
  IF EXISTS(SELECT 1 FROM public.marketplace_versions WHERE kind IN ('source','memory') AND (document->>'manifest_source')::jsonb #>> '{entity,config,context_source,query}' = 'task-inputs@1') THEN
   RAISE EXCEPTION 'registry 0132_accepted_inputs_query_policy cannot be applied: packages declare task-inputs@1'
    USING ERRCODE = '55000', HINT = 'This Query Policy was retired (#2135). Remove those package versions before upgrading.';
  END IF;
 END IF;
 IF to_regclass('public.task_executions') IS NOT NULL THEN
  IF EXISTS(SELECT 1 FROM public.task_executions WHERE
   jsonb_path_exists(context, 'lax $.binding_snapshot.definitions[*].definition ? (@.id != "aidash.memory" && @.config.context_source.type() == "object" && (!exists(@.config.context_source.query) || @.config.context_source.query == null || @.config.context_source.query == "task-inputs@1"))')) THEN
   RAISE EXCEPTION 'registry 0132_accepted_inputs_query_policy cannot be applied: Runs pin definitions that use task-inputs@1, by name or by omitting query'
    USING ERRCODE = '55000', HINT = 'This Query Policy was retired (#2135). Delete those Runs before upgrading.';
  END IF;
 END IF;
END $$;
CREATE OR REPLACE FUNCTION public.aidash_source_declaration_is_valid(value jsonb, operation text) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE tools jsonb; pin jsonb; disclosure jsonb; candidate jsonb;
BEGIN
 IF jsonb_typeof(value) <> 'object' OR value - ARRAY['provider','operation','tools','pin','volatility','query','refresh','disclosure','required_home']::text[] <> '{}'::jsonb
 OR value->>'provider' IS DISTINCT FROM 'aidash.native-context/1' OR value->>'operation' IS DISTINCT FROM operation THEN RETURN false; END IF;
 tools := value->'tools';
 IF jsonb_typeof(tools) IS DISTINCT FROM 'object' OR tools - ARRAY['read','write','detail']::text[] <> '{}'::jsonb
 OR jsonb_typeof(tools->'read') IS DISTINCT FROM 'array' OR jsonb_typeof(tools->'write') IS DISTINCT FROM 'array'
 OR jsonb_array_length(tools->'read')+jsonb_array_length(tools->'write') > 32 THEN RETURN false; END IF;
 FOR candidate IN SELECT jsonb_array_elements((tools->'read') || (tools->'write')) LOOP
  IF NOT COALESCE(public.aidash_qualified_ref_is_valid(candidate),false) THEN RETURN false; END IF;
 END LOOP;
 IF (SELECT count(*) <> count(DISTINCT e) FROM jsonb_array_elements(tools->'read') e)
 OR (SELECT count(*) <> count(DISTINCT e) FROM jsonb_array_elements(tools->'write') e) THEN RETURN false; END IF;
 IF COALESCE(tools->'detail','null'::jsonb) <> 'null'::jsonb AND NOT COALESCE(public.aidash_qualified_ref_is_valid(tools->'detail'),false) THEN RETURN false; END IF;
 IF value ? 'volatility' AND NOT COALESCE(value->>'volatility' IN ('run','step'),false) THEN RETURN false; END IF;
 IF value->>'query' IS DISTINCT FROM 'accepted-inputs-first@1' THEN RETURN false; END IF;
 IF value ? 'refresh' AND value->>'refresh' IS DISTINCT FROM 'revision-bound@1' THEN RETURN false; END IF;
 IF value ? 'required_home' AND jsonb_typeof(value->'required_home') <> 'boolean' THEN RETURN false; END IF;
 disclosure := COALESCE(value->'disclosure','{"previews":false,"query":false}'::jsonb);
 IF jsonb_typeof(disclosure) <> 'object' OR disclosure - ARRAY['previews','query']::text[] <> '{}'::jsonb
 OR jsonb_typeof(disclosure->'previews') IS DISTINCT FROM 'boolean' OR jsonb_typeof(disclosure->'query') IS DISTINCT FROM 'boolean' THEN RETURN false; END IF;
 pin := COALESCE(value->'pin','{"policy":"always"}'::jsonb);
 IF jsonb_typeof(pin) <> 'object' THEN RETURN false; END IF;
 IF pin->>'policy' IN ('always','on_demand') THEN RETURN pin - 'policy' = '{}'::jsonb; END IF;
 RETURN pin->>'policy' = 'scored' AND pin - ARRAY['policy','mode','decider']::text[] = '{}'::jsonb
 AND pin->>'mode' IN ('shadow','enforce') AND COALESCE(public.aidash_qualified_ref_is_valid(pin->'decider'),false)
 AND disclosure->'previews' = 'true'::jsonb AND disclosure->'query' = 'true'::jsonb
 AND NOT (COALESCE(value->'required_home','false'::jsonb) = 'true'::jsonb AND pin->>'mode' = 'enforce');
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
