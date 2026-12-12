-- Preserve earlier extensions of the JSONB allowlist.
DO $$
DECLARE definition text; edited text;
BEGIN
  SELECT pg_get_constraintdef(oid) INTO STRICT definition
    FROM pg_constraint WHERE conrelid = 'registry'::regclass AND conname = 'registry_model_config';
  edited := replace(definition, '''provider_max_output_tokens''::text',
                    '''provider_max_output_tokens''::text, ''max_images_per_request''::text');
  IF edited = definition THEN RAISE EXCEPTION 'Model config allowlist anchor missing: registry_model_config'; END IF;
  ALTER TABLE registry DROP CONSTRAINT registry_model_config;
  EXECUTE format('ALTER TABLE registry ADD CONSTRAINT registry_model_config %s', edited);
END $$;
