DROP POLICY tenant_isolation ON public.memory_synonyms;
ALTER TABLE public.memory_synonyms NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_synonyms DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.memory_remote_document_reads;
ALTER TABLE public.memory_remote_document_reads NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_remote_document_reads DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.memory_document_reads;
ALTER TABLE public.memory_document_reads NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_document_reads DISABLE ROW LEVEL SECURITY;
