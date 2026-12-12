-- The Agent contract admits removing default Tools by name. Default Skill
-- bindings (#1355) are removed the same way, by built-in Skill ID, so the
-- tool-only validator behind this wrapper must not reject those IDs.
DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_agent_before_skill_removals_0112(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'built-in Skill removal contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_agent_bindings_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_agent_bindings_is_valid(', 'FUNCTION public.aidash_agent_before_skill_removals_0112(');
 IF copied = original THEN RAISE EXCEPTION 'Agent contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_agent_bindings_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
 IF jsonb_typeof(value) IS DISTINCT FROM 'object' THEN RETURN false; END IF;
 -- `AgentBindings::validate` owns the exact built-in Skill list; this layer
 -- only needs to keep those IDs away from the tool-only removal check.
 IF value ? 'remove_default' AND jsonb_typeof(value->'remove_default') = 'array' THEN
  value := jsonb_set(value, '{remove_default}', COALESCE((
   SELECT jsonb_agg(e ORDER BY o)
   FROM jsonb_array_elements(value->'remove_default') WITH ORDINALITY AS r(e, o)
   WHERE NOT (jsonb_typeof(e) = 'string' AND (e #>> '{}') LIKE 'aidash.%')
  ), '[]'::jsonb));
 END IF;
 RETURN public.aidash_agent_before_skill_removals_0112(value);
EXCEPTION WHEN OTHERS THEN RETURN false;
END $$;
