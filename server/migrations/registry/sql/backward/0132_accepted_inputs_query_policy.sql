-- DDL only: restore the 0045 body, which also accepts `task-inputs@1`. Every
-- declaration the newer contract admits stays valid.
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
 IF value ? 'query' AND NOT COALESCE(value->>'query' IN ('task-inputs@1','accepted-inputs-first@1'),false) THEN RETURN false; END IF;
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
