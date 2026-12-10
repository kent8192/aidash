-- Retain the validator while a stored definition still uses these operations.
DO $$
DECLARE original text; restored text;
BEGIN
 IF EXISTS (
  SELECT 1 FROM registry
  WHERE kind = 'tool'
    AND metadata #>> '{config,operation}' IN ('memory_repl', 'memory_semantic_search')
 ) THEN
  RAISE EXCEPTION 'registry 0108_memory_query_descriptors cannot be reversed: definitions declare the memory query tools'
   USING ERRCODE = '55000';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_before_memory_queries_0108(jsonb)'::regprocedure);
 restored := replace(original, 'FUNCTION public.aidash_descriptor_before_memory_queries_0108(', 'FUNCTION public.aidash_descriptor_is_valid(');
 IF restored = original THEN RAISE EXCEPTION 'descriptor contract backup header missing'; END IF;
 EXECUTE restored;
 DROP FUNCTION public.aidash_descriptor_before_memory_queries_0108(jsonb);
END $$;
