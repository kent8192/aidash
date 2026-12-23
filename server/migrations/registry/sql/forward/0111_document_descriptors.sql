DO $$
DECLARE original text; copied text;
BEGIN
 IF to_regprocedure('public.aidash_descriptor_before_documents_0111(jsonb)') IS NOT NULL THEN
  RAISE EXCEPTION 'Document descriptor contract backup already exists';
 END IF;
 original := pg_get_functiondef('public.aidash_descriptor_is_valid(jsonb)'::regprocedure);
 copied := replace(original, 'FUNCTION public.aidash_descriptor_is_valid(', 'FUNCTION public.aidash_descriptor_before_documents_0111(');
 IF copied = original THEN RAISE EXCEPTION 'Descriptor contract header missing'; END IF;
 EXECUTE copied;
END $$;

CREATE OR REPLACE FUNCTION public.aidash_descriptor_is_valid(value jsonb) RETURNS boolean
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE sandbox_operation text;
BEGIN
 IF value->>'provider' IS DISTINCT FROM 'core.documents@1' THEN
  RETURN public.aidash_descriptor_before_documents_0111(value);
 END IF;
 sandbox_operation := CASE value->>'operation'
  WHEN 'document_read' THEN 'code_interpreter'
  WHEN 'document_create' THEN 'code_interpreter'
  WHEN 'document_poll' THEN 'python_poll'
  WHEN 'document_cancel' THEN 'python_cancel'
 END;
 IF sandbox_operation IS NULL THEN RETURN false; END IF;
 -- Documents use the same Sandboxed tier, lifecycle shape and narrowing as Python.
 RETURN public.aidash_descriptor_before_documents_0111(value || jsonb_build_object(
  'provider', 'core.sandbox@1', 'operation', sandbox_operation));
END $$;
