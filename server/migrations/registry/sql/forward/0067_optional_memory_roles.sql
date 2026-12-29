-- PostgreSQL trigger function bodies require SQL DDL.
CREATE OR REPLACE FUNCTION public.sync_registry_memory_role_refs() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE config jsonb; binding jsonb; role text; expected text;
BEGIN
 IF TG_OP = 'UPDATE' THEN
  DELETE FROM registry_memory_role_refs WHERE tenant = OLD.tenant AND source_id = OLD.id AND source_version = OLD.version;
 END IF;
 config := NEW.metadata->'config';
 IF NEW.kind = 'agent' THEN
  INSERT INTO registry_memory_role_refs
   SELECT NEW.tenant, NEW.id, NEW.version, value->>'kind', ordinal::integer, value->>'kind', value#>>'{target,id}', value#>>'{target,version}'
   FROM jsonb_array_elements(COALESCE(config->'bindings','[]'::jsonb)) WITH ORDINALITY AS ref(value, ordinal)
   WHERE value->>'kind' IN ('memory','source');
 ELSIF NEW.kind = 'memory' AND config ? 'engine' THEN
  FOREACH role IN ARRAY ARRAY['extraction','derivation','reflection','embedding','reranker','tokenizer'] LOOP
   expected := CASE WHEN role IN ('extraction','derivation','reflection') THEN 'model' ELSE role END;
   binding := config->'policy'->role;
   IF jsonb_typeof(binding) = 'object' THEN
    INSERT INTO registry_memory_role_refs VALUES (NEW.tenant, NEW.id, NEW.version, role, 1, expected, binding->>'id', binding->>'version');
   ELSIF (role IN ('extraction','derivation','reflection') AND binding = '"agent_model"'::jsonb)
      OR (role = 'embedding' AND (binding IS NULL OR binding = 'null'::jsonb)) THEN
    CONTINUE;
   ELSE
    RAISE EXCEPTION 'invalid memory role reference' USING ERRCODE = '23514';
   END IF;
  END LOOP;
 ELSIF NEW.kind = 'source' AND config ? 'scope' THEN
  INSERT INTO registry_memory_role_refs VALUES (NEW.tenant, NEW.id, NEW.version, 'memory', 1, 'memory', config#>>'{memory,id}', config#>>'{memory,version}');
 ELSIF NEW.kind = 'reranker' AND config->>'provider' = 'model' THEN
  INSERT INTO registry_memory_role_refs VALUES (NEW.tenant, NEW.id, NEW.version, 'model', 1, 'model', config#>>'{model,id}', config#>>'{model,version}');
 END IF;
 RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_native_context_before_sources(value jsonb, kind text) RETURNS boolean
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
  OR NOT (policy ?& ARRAY['extraction','derivation','reflection','reranker','tokenizer','semantic_link_min_similarity_millionths','prices','retention','bounds','learn_from_runs','maintain_observations','refresh_mental_models']) THEN
   RETURN false;
  END IF;
  FOREACH key IN ARRAY ARRAY['extraction','derivation','reflection','embedding','reranker','tokenizer'] LOOP
   IF key = 'embedding' AND (NOT (policy ? 'embedding') OR (policy->'embedding') = 'null'::jsonb) THEN
    CONTINUE;
   END IF;
   ref_val := policy->key;
   IF key IN ('extraction','derivation','reflection') AND ref_val = '"agent_model"'::jsonb THEN
    CONTINUE;
   END IF;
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
