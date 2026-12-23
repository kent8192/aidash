-- Restore the previous Agent validator: the wrapped tool-only check becomes
-- the public function again, so a baseline reversal can continue to the older
-- release-pinned migrations that are intentionally irreversible. The check
-- constraint depends on the function, so move it out of the way and put the
-- same expression back after the rename.
DO $$
DECLARE expression text;
BEGIN
 -- The older validator rejects removing a built-in Skill, so re-adding the
 -- constraint would fail on such an Agent with a bare check violation.
 IF EXISTS(
  SELECT 1 FROM registry
  WHERE kind = 'agent'
   AND jsonb_typeof(metadata #> '{config,remove_default}') = 'array'
   AND EXISTS(
    SELECT 1 FROM jsonb_array_elements(metadata #> '{config,remove_default}') AS r(e)
    WHERE jsonb_typeof(e) = 'string' AND (e #>> '{}') LIKE 'aidash.%'))
 THEN
  RAISE EXCEPTION 'registry 0112_builtin_skill_removals cannot be reversed: Agents remove built-in Skills'
   USING ERRCODE = '55000';
 END IF;
 SELECT pg_get_constraintdef(oid) INTO expression
 FROM pg_constraint
 WHERE conname = 'registry_agent_config' AND conrelid = 'registry'::regclass;
 IF expression IS NULL THEN
  RAISE EXCEPTION 'registry_agent_config constraint missing';
 END IF;
 ALTER TABLE registry DROP CONSTRAINT registry_agent_config;
 DROP FUNCTION public.aidash_agent_bindings_is_valid(jsonb);
 ALTER FUNCTION public.aidash_agent_before_skill_removals_0112(jsonb)
  RENAME TO aidash_agent_bindings_is_valid;
 EXECUTE 'ALTER TABLE registry ADD CONSTRAINT registry_agent_config ' || expression;
END $$;
