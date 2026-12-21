SET LOCAL aidash.scope = 'deployment';
-- Rollback precondition: every model Definition stores a provider output
-- maximum. The restored registry_model_output_spec rejects Keyless models
-- that leave it unknown (ADR 0245), so this read-only guard refuses the
-- rollback instead of leaving rows the constraint no longer accepts.
-- registry forces row-level security (0037), so the owner counts every
-- Tenant's Definitions only inside the Deployment Scope.
DO $migration$
DECLARE definition_count bigint;
BEGIN
  SELECT count(*) INTO definition_count FROM registry
   WHERE kind = 'model'
     AND COALESCE(metadata #> '{config,provider_max_output_tokens}', 'null'::jsonb) = 'null'::jsonb;
  IF definition_count > 0 THEN
    RAISE EXCEPTION 'registry 0129_keyless_output cannot be reversed: % Definitions have no provider_max_output_tokens', definition_count
      USING ERRCODE = '55000',
            HINT = 'The restored constraint rejects these immutable records; delete those model Definitions or restore the pre-upgrade database backup instead of reversing this migration.';
  END IF;
END $migration$;
