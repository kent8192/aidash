SET LOCAL aidash.scope = 'deployment';
DO $$
DECLARE definition text; edited text;
BEGIN
  IF EXISTS (SELECT 1 FROM registry WHERE kind = 'model' AND metadata->'config' ? 'max_images_per_request') THEN
    RAISE EXCEPTION 'registry 0122_model_image_cap cannot be reversed while Definitions use max_images_per_request'
      USING ERRCODE = '55000';
  END IF;
  SELECT pg_get_constraintdef(oid) INTO STRICT definition
    FROM pg_constraint WHERE conrelid = 'registry'::regclass AND conname = 'registry_model_config';
  edited := replace(definition, ', ''max_images_per_request''::text', '');
  IF edited = definition THEN RAISE EXCEPTION 'Model config rollback allowlist anchor missing: registry_model_config'; END IF;
  ALTER TABLE registry DROP CONSTRAINT registry_model_config;
  EXECUTE format('ALTER TABLE registry ADD CONSTRAINT registry_model_config %s', edited);
END $$;
