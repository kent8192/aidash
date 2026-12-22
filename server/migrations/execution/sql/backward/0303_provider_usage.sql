SET LOCAL aidash.scope = 'deployment';
-- Rollback precondition: every Usage Record still carries its Request Estimate.
-- Records written after ADR 0245 have none, and restoring NOT NULL would
-- require synthesizing estimates or deleting billing rows. This read-only
-- guard refuses the rollback instead. inference_usage forces row-level
-- security (0043), so the owner counts every Tenant's records only inside
-- the Deployment Scope.
DO $migration$
DECLARE usage_count bigint;
BEGIN
  SELECT count(*) INTO usage_count FROM inference_usage
   WHERE estimated_tokens IS NULL
      OR estimator IS NULL
      OR estimator_version IS NULL
      OR estimate_confidence IS NULL
      OR calibration_sample IS NULL;
  IF usage_count > 0 THEN
    RAISE EXCEPTION 'execution 0303_provider_usage cannot be reversed: % Usage Records have no Request Estimate', usage_count
      USING ERRCODE = '55000',
            HINT = 'The restored NOT NULL columns cannot hold usage recorded without a local estimate; restore the pre-upgrade database backup instead of reversing this migration.';
  END IF;
END $migration$;
