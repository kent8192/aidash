SET LOCAL aidash.scope = 'deployment';
UPDATE "invocations" SET "status" = 'UNRECORDED', "delivery_pending" = false, "uncertain_reason" = NULL WHERE "status" = 'STARTED' AND EXISTS (SELECT 1 FROM "task_executions" AS "run" WHERE "run"."id" = "invocations"."run_id" AND "run"."phase" IN ('COMPLETED', 'FAILED', 'CANCELLED'));
