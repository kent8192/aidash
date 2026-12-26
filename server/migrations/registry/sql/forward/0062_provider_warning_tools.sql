-- PostgreSQL function bodies cannot be expressed by typed Reinhardt DDL operations.
-- Extend the closed Provider union; retain all prior validation functions and OIDs.
DO $$
DECLARE original text; copied text; name text; backup text;
BEGIN
 FOREACH name IN ARRAY ARRAY['aidash_provider_tool_binding_is_valid','aidash_descriptor_is_valid'] LOOP
  backup := name || '_before_warning_0051';
  IF to_regprocedure('public.' || backup || '(jsonb)') IS NOT NULL THEN RAISE EXCEPTION 'warning contract backup already exists'; END IF;
  original := pg_get_functiondef(('public.' || name || '(jsonb)')::regprocedure);
  copied := replace(original, 'FUNCTION public.' || name || '(', 'FUNCTION public.' || backup || '(');
  IF copied = original THEN RAISE EXCEPTION 'contract header missing'; END IF;
  EXECUTE copied;
 END LOOP;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_provider_tool_binding_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE
 parameters jsonb;
 environment jsonb;
 network_policy jsonb;
 elem jsonb;
 matched boolean := false;
BEGIN
 IF public.aidash_provider_tool_binding_is_valid_before_warning_0051(value) THEN RETURN true; END IF;
 IF jsonb_typeof(value) IS DISTINCT FROM 'object'
 OR value - ARRAY['max_tool_calls','parameters']::text[] <> '{}'::jsonb
 OR NOT (value ?& ARRAY['max_tool_calls','parameters'])
 OR jsonb_typeof(value->'max_tool_calls') IS DISTINCT FROM 'number'
 OR NOT ((value->>'max_tool_calls') ~ '^[1-9][0-9]*$')
 OR (value->>'max_tool_calls')::numeric NOT BETWEEN 1 AND 8
 OR jsonb_typeof(value->'parameters') IS DISTINCT FROM 'object' THEN
  RETURN false;
 END IF;
 parameters := value->'parameters';
 IF parameters ?& ARRAY['model','max_completion_tokens','forward_transcript','stream']
 AND parameters - ARRAY['model','max_completion_tokens','forward_transcript','stream','instructions']::text[] = '{}'::jsonb THEN
  IF jsonb_typeof(parameters->'model') IS DISTINCT FROM 'string'
  OR char_length(parameters->>'model') NOT BETWEEN 3 AND 200
  OR NOT ((parameters->>'model') ~ '^[a-zA-Z0-9_~.-]+/[a-zA-Z0-9_~./-]+$')
  OR (parameters->>'model') ~ '^openrouter/'
  OR jsonb_typeof(parameters->'max_completion_tokens') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_completion_tokens') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_completion_tokens')::numeric NOT BETWEEN 1 AND 8192
  OR jsonb_typeof(parameters->'forward_transcript') IS DISTINCT FROM 'boolean'
  OR (parameters->'stream') IS DISTINCT FROM 'false'::jsonb THEN
   RETURN false;
  END IF;
  IF parameters ? 'instructions'
  AND (jsonb_typeof(parameters->'instructions') IS DISTINCT FROM 'string'
       OR char_length(parameters->>'instructions') > 8192) THEN
   RETURN false;
  END IF;
  matched := true;
 ELSIF parameters ?& ARRAY['model','max_completion_tokens','max_tool_calls','tools','inherit_functions']
 AND parameters - ARRAY['model','max_completion_tokens','max_tool_calls','tools','inherit_functions','instructions']::text[] = '{}'::jsonb THEN
  IF jsonb_typeof(parameters->'model') IS DISTINCT FROM 'string'
  OR char_length(parameters->>'model') NOT BETWEEN 3 AND 200
  OR NOT ((parameters->>'model') ~ '^[a-zA-Z0-9_~.-]+/[a-zA-Z0-9_~./-]+$')
  OR (parameters->>'model') ~ '^openrouter/'
  OR jsonb_typeof(parameters->'max_completion_tokens') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_completion_tokens') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_completion_tokens')::numeric NOT BETWEEN 1 AND 8192
  OR jsonb_typeof(parameters->'max_tool_calls') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_tool_calls') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_tool_calls')::numeric NOT BETWEEN 1 AND 4
  OR (parameters->'tools') IS DISTINCT FROM '[]'::jsonb
  OR (parameters->'inherit_functions') IS DISTINCT FROM 'false'::jsonb THEN
   RETURN false;
  END IF;
  IF parameters ? 'instructions'
  AND (jsonb_typeof(parameters->'instructions') IS DISTINCT FROM 'string'
       OR char_length(parameters->>'instructions') > 8192) THEN
   RETURN false;
  END IF;
  matched := true;
 ELSIF parameters ? 'max_results'
 AND parameters - ARRAY['max_results']::text[] = '{}'::jsonb THEN
  IF jsonb_typeof(parameters->'max_results') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_results') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_results')::numeric NOT BETWEEN 1 AND 10 THEN
   RETURN false;
  END IF;
  matched := true;
 ELSIF parameters ?& ARRAY['engine','environment']
 AND parameters - ARRAY['engine','environment']::text[] = '{}'::jsonb THEN
  environment := parameters->'environment';
  IF (parameters->'engine') IS DISTINCT FROM '"openrouter"'::jsonb
  OR jsonb_typeof(environment) IS DISTINCT FROM 'object'
  OR environment - ARRAY['type','network_policy']::text[] <> '{}'::jsonb
  OR NOT (environment ?& ARRAY['type','network_policy'])
  OR (environment->'type') IS DISTINCT FROM '"container_reference"'::jsonb
  OR jsonb_typeof(environment->'network_policy') IS DISTINCT FROM 'object' THEN
   RETURN false;
  END IF;
  network_policy := environment->'network_policy';
  IF network_policy = '{"type":"disabled"}'::jsonb THEN
   matched := true;
  ELSIF network_policy ?& ARRAY['type','allowed_domains']
  AND network_policy - ARRAY['type','allowed_domains']::text[] = '{}'::jsonb
  AND (network_policy->'type') = '"allowlist"'::jsonb
  AND jsonb_typeof(network_policy->'allowed_domains') = 'array'
  AND jsonb_array_length(network_policy->'allowed_domains') BETWEEN 1 AND 32 THEN
   FOR elem IN SELECT jsonb_array_elements(network_policy->'allowed_domains') LOOP
    IF jsonb_typeof(elem) IS DISTINCT FROM 'string'
    OR char_length(elem #>> '{}') NOT BETWEEN 1 AND 253
    OR NOT ((elem #>> '{}') ~ '^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$') THEN
     RETURN false;
    END IF;
   END LOOP;
   matched := true;
  END IF;
 END IF;
 RETURN matched;
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE operation text;
BEGIN
 operation := CASE value->>'provider'
 WHEN 'provider.openrouter.advisor@1' THEN 'provider_advisor' WHEN 'openrouter:advisor' THEN 'provider_advisor'
 WHEN 'provider.openrouter.subagent@1' THEN 'provider_subagent' WHEN 'openrouter:subagent' THEN 'provider_subagent'
 WHEN 'provider.openrouter.experimental__search_models@1' THEN 'provider_search_models' WHEN 'openrouter:experimental__search_models' THEN 'provider_search_models'
 WHEN 'provider.openrouter.tool_search@1' THEN 'provider_tool_search' WHEN 'openrouter:tool_search' THEN 'provider_tool_search'
 WHEN 'provider.openrouter.shell@1' THEN 'provider_shell' WHEN 'openrouter:shell' THEN 'provider_shell'
 END;
 IF operation IS NULL THEN RETURN public.aidash_descriptor_is_valid_before_warning_0051(value); END IF;
 IF value->>'operation' IS DISTINCT FROM operation OR value->>'default_alias' IS DISTINCT FROM operation THEN RETURN false; END IF;
 -- Reuse the established descriptor shape/tier/no-transport rules, without relaxing them.
 RETURN public.aidash_descriptor_is_valid_before_warning_0051(value || '{"provider":"provider.openrouter.datetime@1","operation":"provider_datetime","default_alias":"provider_datetime"}'::jsonb);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
