-- Preserve earlier extensions of the JSONB allowlist.
DO $$
DECLARE definition text; edited text;
BEGIN
  SELECT pg_get_constraintdef(oid) INTO STRICT definition
    FROM pg_constraint WHERE conrelid = 'registry'::regclass AND conname = 'registry_model_config';
  edited := replace(definition, '''provider_max_output_tokens''::text',
                    '''provider_max_output_tokens''::text, ''model_family''::text');
  IF edited = definition THEN RAISE EXCEPTION 'Model config allowlist anchor missing: registry_model_config'; END IF;
  ALTER TABLE registry DROP CONSTRAINT registry_model_config;
  EXECUTE format('ALTER TABLE registry ADD CONSTRAINT registry_model_config %s', edited);
END $$;

ALTER TABLE registry ADD CONSTRAINT registry_model_family CHECK (
  kind <> 'model'
  OR NOT (metadata->'config' ? 'model_family')
  OR COALESCE(metadata #> '{config,model_family}', 'null'::jsonb) = 'null'::jsonb
  OR (
    (metadata #>> '{config,provider}') = 'openai_compatible'
    AND jsonb_typeof(metadata #> '{config,model_family}') = 'string'
    AND (metadata #>> '{config,model_family}') ~ '^[a-z0-9_-]{1,64}$'
  )
);
