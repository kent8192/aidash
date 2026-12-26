-- PostgreSQL function bodies have no typed Reinhardt migration operation. DDL only.
-- Preserve the current Agent/descriptor contracts, including Context Sources,
-- Agent Plugins, completion and deferred Exposure, by delegating their old rules.
DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_agent_before_provider_tools_0050(jsonb)') IS NOT NULL
 OR to_regprocedure('public.aidash_descriptor_before_provider_tools_0050(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'Provider tool contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_agent_bindings_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_agent_bindings_is_valid(', 'FUNCTION public.aidash_agent_before_provider_tools_0050(');
 IF copied = original THEN RAISE EXCEPTION 'Agent contract function header missing'; END IF;
 EXECUTE copied;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_provider_tools_0050(');
 IF copied = original THEN RAISE EXCEPTION 'Descriptor contract function header missing'; END IF;
 EXECUTE copied;
END $$;

-- This is the closed v1 Binding union: defaults are authored explicitly and no
-- engine/panel default can silently expand spending. Exact tool-type matching
-- and immutable parameter digests remain the application/broker boundary.
CREATE OR REPLACE FUNCTION public.aidash_provider_tool_binding_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE
 parameters jsonb;
 key text;
 domain_list jsonb;
 elem jsonb;
 matched boolean := false;
BEGIN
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
 IF parameters ?& ARRAY['engine','max_results','max_total_results']
 AND parameters - ARRAY['engine','max_results','max_total_results','allowed_domains','excluded_domains']::text[] = '{}'::jsonb
 AND NOT (parameters ? 'allowed_domains' AND parameters ? 'excluded_domains') THEN
  IF jsonb_typeof(parameters->'engine') IS DISTINCT FROM 'string'
  OR NOT ((parameters->>'engine') IN ('exa','parallel','perplexity'))
  OR jsonb_typeof(parameters->'max_results') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_results') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_results')::numeric NOT BETWEEN 1 AND 10
  OR jsonb_typeof(parameters->'max_total_results') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_total_results') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_total_results')::numeric NOT BETWEEN 1 AND 30
  OR (parameters->>'max_total_results')::numeric < (parameters->>'max_results')::numeric THEN
   RETURN false;
  END IF;
  FOREACH key IN ARRAY ARRAY['allowed_domains','excluded_domains'] LOOP
   IF parameters ? key THEN
    domain_list := parameters->key;
    IF jsonb_typeof(domain_list) IS DISTINCT FROM 'array'
    OR jsonb_array_length(domain_list) NOT BETWEEN 1 AND 32 THEN
     RETURN false;
    END IF;
    FOR elem IN SELECT jsonb_array_elements(domain_list) LOOP
     IF jsonb_typeof(elem) IS DISTINCT FROM 'string'
     OR char_length(elem #>> '{}') NOT BETWEEN 1 AND 253
     OR NOT ((elem #>> '{}') ~ '^[a-zA-Z0-9.-]+$') THEN
      RETURN false;
     END IF;
    END LOOP;
   END IF;
  END LOOP;
  matched := true;
 ELSIF parameters ?& ARRAY['engine','max_content_tokens']
 AND parameters - ARRAY['engine','max_content_tokens','allowed_domains','blocked_domains']::text[] = '{}'::jsonb THEN
  IF jsonb_typeof(parameters->'engine') IS DISTINCT FROM 'string'
  OR NOT ((parameters->>'engine') IN ('openrouter','exa','parallel'))
  OR jsonb_typeof(parameters->'max_content_tokens') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_content_tokens') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_content_tokens')::numeric NOT BETWEEN 1 AND 16384 THEN
   RETURN false;
  END IF;
  FOREACH key IN ARRAY ARRAY['allowed_domains','blocked_domains'] LOOP
   IF parameters ? key THEN
    domain_list := parameters->key;
    IF jsonb_typeof(domain_list) IS DISTINCT FROM 'array'
    OR jsonb_array_length(domain_list) NOT BETWEEN 1 AND 32 THEN
     RETURN false;
    END IF;
    FOR elem IN SELECT jsonb_array_elements(domain_list) LOOP
     IF jsonb_typeof(elem) IS DISTINCT FROM 'string'
     OR char_length(elem #>> '{}') NOT BETWEEN 1 AND 253
     OR NOT ((elem #>> '{}') ~ '^[a-zA-Z0-9.-]+$') THEN
      RETURN false;
     END IF;
    END LOOP;
   END IF;
  END LOOP;
  matched := true;
 ELSIF parameters ? 'timezone'
 AND parameters - ARRAY['timezone']::text[] = '{}'::jsonb THEN
  IF jsonb_typeof(parameters->'timezone') IS DISTINCT FROM 'string'
  OR char_length(parameters->>'timezone') NOT BETWEEN 1 AND 128
  OR NOT ((parameters->>'timezone') ~ '^[-A-Za-z0-9/_+]+$') THEN
   RETURN false;
  END IF;
  matched := true;
 ELSIF parameters ?& ARRAY['analysis_models','model','max_tool_calls','max_completion_tokens']
 AND parameters - ARRAY['analysis_models','model','max_tool_calls','max_completion_tokens']::text[] = '{}'::jsonb THEN
  IF jsonb_typeof(parameters->'analysis_models') IS DISTINCT FROM 'array'
  OR jsonb_array_length(parameters->'analysis_models') NOT BETWEEN 1 AND 4
  OR jsonb_typeof(parameters->'model') IS DISTINCT FROM 'string'
  OR char_length(parameters->>'model') NOT BETWEEN 3 AND 200
  OR NOT ((parameters->>'model') ~ '^[a-zA-Z0-9_~.-]+/[a-zA-Z0-9_~./-]+$')
  OR (parameters->>'model') ~ '^openrouter/'
  OR jsonb_typeof(parameters->'max_tool_calls') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_tool_calls') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_tool_calls')::numeric NOT BETWEEN 1 AND 4
  OR jsonb_typeof(parameters->'max_completion_tokens') IS DISTINCT FROM 'number'
  OR NOT ((parameters->>'max_completion_tokens') ~ '^[1-9][0-9]*$')
  OR (parameters->>'max_completion_tokens')::numeric NOT BETWEEN 1 AND 8192 THEN
   RETURN false;
  END IF;
  FOR elem IN SELECT jsonb_array_elements(parameters->'analysis_models') LOOP
   IF jsonb_typeof(elem) IS DISTINCT FROM 'string'
   OR char_length(elem #>> '{}') NOT BETWEEN 3 AND 200
   OR NOT ((elem #>> '{}') ~ '^[a-zA-Z0-9_~.-]+/[a-zA-Z0-9_~./-]+$')
   OR (elem #>> '{}') ~ '^openrouter/' THEN
    RETURN false;
   END IF;
  END LOOP;
  matched := true;
 END IF;
 RETURN matched;
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_agent_bindings_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE item jsonb; restriction jsonb; edges jsonb := '[]'::jsonb;
BEGIN
 IF jsonb_typeof(value) IS DISTINCT FROM 'object'
 OR jsonb_typeof(COALESCE(value->'bindings','[]'::jsonb)) IS DISTINCT FROM 'array' THEN RETURN false; END IF;
 FOR item IN SELECT jsonb_array_elements(COALESCE(value->'bindings','[]'::jsonb)) LOOP
  restriction := COALESCE(item->'narrow','{}'::jsonb);
  IF jsonb_typeof(item) IS DISTINCT FROM 'object' OR jsonb_typeof(restriction) IS DISTINCT FROM 'object' THEN RETURN false; END IF;
  IF COALESCE(restriction->'provider_tool','null'::jsonb) <> 'null'::jsonb
  AND NOT COALESCE(item->>'kind' IN ('tool','bundle') AND public.aidash_provider_tool_binding_is_valid(restriction->'provider_tool'),false) THEN RETURN false; END IF;
  item := jsonb_set(item, '{narrow}', restriction - 'provider_tool');
  edges := edges || jsonb_build_array(item);
 END LOOP;
 RETURN public.aidash_agent_before_provider_tools_0050(jsonb_set(value, '{bindings}', edges));
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE restriction jsonb; operation text;
BEGIN
 restriction := COALESCE(value->'narrow','{}'::jsonb);
 IF jsonb_typeof(restriction) IS DISTINCT FROM 'object' THEN RETURN false; END IF;
 -- Definition parameters are not an author-controlled Binding. Only the
 -- Deployment's canonical, immutable descriptor can claim the Provider tier.
 IF COALESCE(restriction->'provider_tool','null'::jsonb) <> 'null'::jsonb THEN RETURN false; END IF;
 restriction := restriction - 'provider_tool';
 IF value->>'tier' = 'provider' OR value->>'provider' LIKE 'provider.openrouter.%' OR value->>'provider' LIKE 'openrouter:%' THEN
  operation := CASE value->>'provider'
   WHEN 'provider.openrouter.web_search@1' THEN 'provider_web_search' WHEN 'openrouter:web_search' THEN 'provider_web_search'
   WHEN 'provider.openrouter.web_fetch@1' THEN 'provider_web_fetch' WHEN 'openrouter:web_fetch' THEN 'provider_web_fetch'
   WHEN 'provider.openrouter.datetime@1' THEN 'provider_datetime' WHEN 'openrouter:datetime' THEN 'provider_datetime'
   WHEN 'provider.openrouter.fusion@1' THEN 'provider_fusion' WHEN 'openrouter:fusion' THEN 'provider_fusion' END;
  RETURN COALESCE(jsonb_typeof(value) = 'object'
   AND value - ARRAY['registry_deployment','provider','operation','default_alias','tier','narrow','transport','lifecycle']::text[] = '{}'::jsonb
   AND value->>'registry_deployment' ~ '^aidash://[A-Za-z0-9-]{1,100}$'
   AND operation IS NOT NULL AND value->>'operation' = operation AND value->>'default_alias' = operation
   AND value->>'tier' = 'provider' AND restriction = '{}'::jsonb
   AND COALESCE(value->'transport','null'::jsonb) = 'null'::jsonb
   AND COALESCE(value->'lifecycle','null'::jsonb) = 'null'::jsonb,false);
 END IF;
 RETURN public.aidash_descriptor_before_provider_tools_0050(jsonb_set(value, '{narrow}', restriction));
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
