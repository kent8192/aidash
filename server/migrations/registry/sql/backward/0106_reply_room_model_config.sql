-- Restore the pre-upgrade key only where the retained provider maximum still
-- satisfies the older registry_model_config bounds. provider_max_output_tokens
-- stays because #1242 allowed both keys; dropping it could discard a value an
-- operator set directly.
SET LOCAL aidash.scope = 'deployment';
ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry
   SET metadata = jsonb_set(
       metadata,
       '{config,max_output_tokens}',
       metadata #> '{config,provider_max_output_tokens}',
       true)
 WHERE kind = 'model'
   AND metadata -> 'config' ? 'provider_max_output_tokens'
   AND NOT (metadata -> 'config' ? 'max_output_tokens')
   AND (metadata #>> '{config,provider_max_output_tokens}') ~ '^[1-9][0-9]{0,9}$'
   AND (metadata #>> '{config,provider_max_output_tokens}')::numeric
       <= LEAST(4294967295, (metadata #>> '{config,context_window}')::numeric);
ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence;
