SET LOCAL aidash.scope = 'deployment';
UPDATE "invocations" SET "status" = 'STARTED' WHERE "status" = 'UNRECORDED';
