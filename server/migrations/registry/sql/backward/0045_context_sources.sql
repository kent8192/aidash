-- Restore earlier validators only after removing declarations requiring them.
DO $$ BEGIN
 IF EXISTS(SELECT 1 FROM registry WHERE (metadata->'config') ? 'context_source' OR metadata#>>'{config,source,adapter}' = 'workspace_observation') THEN RAISE EXCEPTION 'remove context source declarations before rollback'; END IF;
END $$;
CREATE OR REPLACE FUNCTION public.aidash_context_is_valid(value jsonb, kind text) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE source jsonb; adapter text;
BEGIN
 IF jsonb_typeof(value) <> 'object' OR value - ARRAY['schema_version','source']::text[] <> '{}'::jsonb
 OR value->'schema_version' IS DISTINCT FROM '1'::jsonb OR jsonb_typeof(value->'source') <> 'object' THEN RETURN false; END IF;
 source := value->'source'; adapter := source->>'adapter';
 IF kind = 'memory' THEN RETURN adapter IN ('conversation_memory','semantic_memory') AND source - 'adapter' = '{}'::jsonb; END IF;
 IF kind <> 'source' THEN RETURN false; END IF;
 RETURN CASE adapter
 WHEN 'workspace_retrieval' THEN source - ARRAY['adapter','on_unavailable']::text[] = '{}'::jsonb
  AND (NOT source ? 'on_unavailable' OR (jsonb_typeof(source->'on_unavailable') = 'string' AND source->>'on_unavailable' IN ('pause','degrade')))
 WHEN 'private_references' THEN source - ARRAY['adapter','digest']::text[] = '{}'::jsonb AND source->>'digest' ~ '^[a-fA-F0-9]{64}$'
 WHEN 'reference_attachments' THEN source - ARRAY['adapter','references']::text[] = '{}'::jsonb AND jsonb_typeof(source->'references') = 'array' AND jsonb_array_length(source->'references') BETWEEN 1 AND 8
 WHEN 'skill_attachments' THEN source - ARRAY['adapter','attachments']::text[] = '{}'::jsonb AND jsonb_typeof(source->'attachments') = 'array' AND jsonb_array_length(source->'attachments') BETWEEN 1 AND 16
 WHEN 'skill_roots' THEN source - ARRAY['adapter','roots']::text[] = '{}'::jsonb AND jsonb_typeof(source->'roots') = 'array' AND jsonb_array_length(source->'roots') BETWEEN 1 AND 8 AND NOT jsonb_path_exists(source->'roots','strict $[*] ? (@.type() != "string")')
 ELSE false END;
EXCEPTION WHEN OTHERS THEN RETURN false;
END
$$;

CREATE OR REPLACE FUNCTION public.aidash_native_context_is_valid(value jsonb, kind text) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE
 policy jsonb;
 prices jsonb;
 retention jsonb;
 bounds jsonb;
 ref_val jsonb;
 rate_val jsonb;
 key text;
 max_val numeric;
BEGIN
 IF kind = 'memory' THEN
  IF jsonb_typeof(value) IS DISTINCT FROM 'object'
  OR value - ARRAY['engine','policy']::text[] <> '{}'::jsonb
  OR NOT (value ?& ARRAY['engine','policy'])
  OR (value->'engine') IS DISTINCT FROM '"hindsight_rust"'::jsonb
  OR jsonb_typeof(value->'policy') IS DISTINCT FROM 'object' THEN
   RETURN false;
  END IF;
  policy := value->'policy';
  IF policy - ARRAY['extraction','derivation','reflection','embedding','reranker','tokenizer','semantic_link_min_similarity_millionths','prices','retention','bounds','learn_from_runs','maintain_observations','refresh_mental_models']::text[] <> '{}'::jsonb
  OR NOT (policy ?& ARRAY['extraction','derivation','reflection','embedding','reranker','tokenizer','semantic_link_min_similarity_millionths','prices','retention','bounds','learn_from_runs','maintain_observations','refresh_mental_models']) THEN
   RETURN false;
  END IF;
  FOREACH key IN ARRAY ARRAY['extraction','derivation','reflection','embedding','reranker','tokenizer'] LOOP
   ref_val := policy->key;
   IF jsonb_typeof(ref_val) IS DISTINCT FROM 'object'
   OR ref_val - ARRAY['id','version']::text[] <> '{}'::jsonb
   OR NOT (ref_val ?& ARRAY['id','version'])
   OR jsonb_typeof(ref_val->'id') IS DISTINCT FROM 'string'
   OR char_length(ref_val->>'id') < 1
   OR jsonb_typeof(ref_val->'version') IS DISTINCT FROM 'string'
   OR NOT ((ref_val->>'version') ~ '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:[-+][^\r\n]+)?$') THEN
    RETURN false;
   END IF;
  END LOOP;
  IF jsonb_typeof(policy->'semantic_link_min_similarity_millionths') IS DISTINCT FROM 'number'
  OR NOT ((policy->>'semantic_link_min_similarity_millionths') ~ '^[1-9][0-9]*$')
  OR (policy->>'semantic_link_min_similarity_millionths')::numeric NOT BETWEEN 1 AND 1000000
  OR jsonb_typeof(policy->'learn_from_runs') IS DISTINCT FROM 'boolean'
  OR jsonb_typeof(policy->'maintain_observations') IS DISTINCT FROM 'boolean'
  OR jsonb_typeof(policy->'refresh_mental_models') IS DISTINCT FROM 'boolean' THEN
   RETURN false;
  END IF;
  prices := policy->'prices';
  IF jsonb_typeof(prices) IS DISTINCT FROM 'object'
  OR prices - ARRAY['extraction','derivation','reflection','embedding','reranker']::text[] <> '{}'::jsonb
  OR NOT (prices ?& ARRAY['extraction','derivation','reflection','embedding','reranker']) THEN
   RETURN false;
  END IF;
  FOREACH key IN ARRAY ARRAY['extraction','derivation','reflection','embedding','reranker'] LOOP
   rate_val := prices->key;
   IF jsonb_typeof(rate_val) IS DISTINCT FROM 'object'
   OR rate_val - ARRAY['input_per_million','output_per_million']::text[] <> '{}'::jsonb
   OR NOT (rate_val ?& ARRAY['input_per_million','output_per_million'])
   OR jsonb_typeof(rate_val->'input_per_million') IS DISTINCT FROM 'number'
   OR NOT ((rate_val->>'input_per_million') ~ '^(0|[1-9][0-9]*)$')
   OR (rate_val->>'input_per_million')::numeric NOT BETWEEN 0 AND 18446744073709551615
   OR jsonb_typeof(rate_val->'output_per_million') IS DISTINCT FROM 'number'
   OR NOT ((rate_val->>'output_per_million') ~ '^(0|[1-9][0-9]*)$')
   OR (rate_val->>'output_per_million')::numeric NOT BETWEEN 0 AND 18446744073709551615 THEN
    RETURN false;
   END IF;
  END LOOP;
  retention := policy->'retention';
  IF jsonb_typeof(retention) IS DISTINCT FROM 'object'
  OR retention - ARRAY['unit_max_age_days','candidate_days','history_days','history_versions','model_result_days','backup_days','purge_after_seconds','purge_batch','max_unit_records','max_model_operations']::text[] <> '{}'::jsonb
  OR NOT (retention ?& ARRAY['candidate_days','history_days','history_versions','model_result_days','backup_days','purge_after_seconds','purge_batch','max_unit_records','max_model_operations']) THEN
   RETURN false;
  END IF;
  IF retention ? 'unit_max_age_days' AND (retention->'unit_max_age_days') <> 'null'::jsonb THEN
   IF jsonb_typeof(retention->'unit_max_age_days') IS DISTINCT FROM 'number'
   OR NOT ((retention->>'unit_max_age_days') ~ '^[1-9][0-9]*$')
   OR (retention->>'unit_max_age_days')::numeric NOT BETWEEN 1 AND 3650 THEN
    RETURN false;
   END IF;
  END IF;
  FOREACH key IN ARRAY ARRAY['candidate_days','history_days','history_versions','model_result_days','backup_days','purge_after_seconds','purge_batch','max_unit_records','max_model_operations'] LOOP
   max_val := CASE
    WHEN key IN ('candidate_days','history_days','model_result_days','backup_days') THEN 3650
    WHEN key IN ('history_versions','purge_batch') THEN 1024
    WHEN key = 'purge_after_seconds' THEN 86400
    ELSE 2147483647
   END;
   IF jsonb_typeof(retention->key) IS DISTINCT FROM 'number'
   OR NOT ((retention->>key) ~ '^[1-9][0-9]*$')
   OR (retention->>key)::numeric NOT BETWEEN 1 AND max_val THEN
    RETURN false;
   END IF;
  END LOOP;
  bounds := policy->'bounds';
  IF jsonb_typeof(bounds) IS DISTINCT FROM 'object'
  OR bounds - ARRAY['max_unit_bytes','max_input_bytes','max_units','max_candidates','max_entities','max_evidence','max_links','max_graph_hops','max_graph_visits','max_results','max_context_tokens','max_model_calls','max_model_tokens','max_cost_micros','max_retries','max_call_seconds']::text[] <> '{}'::jsonb
  OR NOT (bounds ?& ARRAY['max_unit_bytes','max_input_bytes','max_units','max_candidates','max_entities','max_evidence','max_links','max_graph_hops','max_graph_visits','max_results','max_context_tokens','max_model_calls','max_model_tokens','max_cost_micros','max_retries','max_call_seconds']) THEN
   RETURN false;
  END IF;
  FOREACH key IN ARRAY ARRAY['max_unit_bytes','max_input_bytes','max_units','max_candidates','max_entities','max_evidence','max_links','max_graph_hops','max_graph_visits','max_results','max_context_tokens','max_model_calls','max_model_tokens','max_cost_micros','max_retries','max_call_seconds'] LOOP
   max_val := CASE WHEN key = 'max_cost_micros' THEN 9223372036854775807::numeric ELSE 2147483647::numeric END;
   IF jsonb_typeof(bounds->key) IS DISTINCT FROM 'number'
   OR NOT ((bounds->>key) ~ '^[1-9][0-9]*$')
   OR (bounds->>key)::numeric NOT BETWEEN 1 AND max_val THEN
    RETURN false;
   END IF;
  END LOOP;
  RETURN (bounds->>'max_candidates')::numeric <= (bounds->>'max_units')::numeric
    AND (bounds->>'max_results')::numeric <= (bounds->>'max_candidates')::numeric
    AND (retention->>'max_unit_records')::numeric >= (bounds->>'max_units')::numeric;
 ELSIF kind = 'source' THEN
  IF jsonb_typeof(value) IS DISTINCT FROM 'object'
  OR value - ARRAY['scope','memory','max_tokens']::text[] <> '{}'::jsonb
  OR NOT (value ?& ARRAY['scope','memory','max_tokens'])
  OR jsonb_typeof(value->'scope') IS DISTINCT FROM 'string'
  OR NOT ((value->>'scope') IN ('participant','workspace'))
  OR jsonb_typeof(value->'max_tokens') IS DISTINCT FROM 'number'
  OR NOT ((value->>'max_tokens') ~ '^[1-9][0-9]*$')
  OR (value->>'max_tokens')::numeric NOT BETWEEN 1 AND 2147483647 THEN
   RETURN false;
  END IF;
  ref_val := value->'memory';
  RETURN jsonb_typeof(ref_val) = 'object'
    AND ref_val - ARRAY['id','version']::text[] = '{}'::jsonb
    AND (ref_val ?& ARRAY['id','version'])
    AND jsonb_typeof(ref_val->'id') = 'string'
    AND char_length(ref_val->>'id') >= 1
    AND jsonb_typeof(ref_val->'version') = 'string'
    AND ((ref_val->>'version') ~ '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:[-+][^\r\n]+)?$');
 ELSE RETURN false; END IF;
EXCEPTION WHEN OTHERS THEN RETURN false;
END
$$;

DROP FUNCTION public.aidash_native_context_before_sources(jsonb,text);
DROP FUNCTION public.aidash_source_declaration_is_valid(jsonb,text);
