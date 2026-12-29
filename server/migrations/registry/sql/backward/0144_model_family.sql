SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE definition text; edited text;
BEGIN
  IF EXISTS (SELECT 1 FROM registry WHERE kind = 'model' AND metadata->'config' ? 'model_family') THEN
    RAISE EXCEPTION 'registry 0144_model_family cannot be reversed while Definitions use model_family'
      USING ERRCODE = '55000';
  END IF;
  ALTER TABLE registry DROP CONSTRAINT IF EXISTS registry_model_family;
  SELECT pg_get_constraintdef(oid) INTO STRICT definition
    FROM pg_constraint WHERE conrelid = 'registry'::regclass AND conname = 'registry_model_config';
  edited := replace(definition, ', ''model_family''::text', '');
  IF edited = definition THEN RAISE EXCEPTION 'Model config rollback allowlist anchor missing: registry_model_config'; END IF;
  ALTER TABLE registry DROP CONSTRAINT registry_model_config;
  EXECUTE format('ALTER TABLE registry ADD CONSTRAINT registry_model_config %s', edited);
END $$;
