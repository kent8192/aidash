-- JSONB data rewrite and Registry write-fence DDL have no typed Reinhardt
-- operation. A non-null provider maximum already recorded by #1242 wins.
-- Otherwise retain the old administrator cap or the pre-#1210 default.
-- Registry rows store no digest over metadata (binding digests are computed
-- on demand), so this rewrite needs no rehash.
SET LOCAL aidash.scope = 'deployment';
ALTER TABLE public.registry DISABLE TRIGGER marketplace_registry_fence;
UPDATE public.registry
   SET metadata = jsonb_set(
       metadata,
       '{config,provider_max_output_tokens}',
       COALESCE(
           NULLIF(metadata #> '{config,max_output_tokens}', 'null'::jsonb),
           to_jsonb(LEAST(4096, GREATEST(256, (metadata #>> '{config,context_window}')::bigint / 8)))
       ),
       true)
 WHERE kind = 'model'
   AND metadata #>> '{config,provider_max_output_tokens}' IS NULL;
UPDATE public.registry
   SET metadata = jsonb_set(
       metadata,
       '{config}',
       (metadata -> 'config') - 'max_output_tokens')
 WHERE kind = 'model'
   AND metadata -> 'config' ? 'max_output_tokens';
ALTER TABLE public.registry ENABLE TRIGGER marketplace_registry_fence;
