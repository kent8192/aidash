DROP TRIGGER journal_document_fence ON public.memory_documents;
DROP TRIGGER journal_source_fence ON public.memory_sources;
DROP TRIGGER journal_provenance_fence ON public.memory_document_sources;
DROP TRIGGER journal_amendment_fence ON public.memory_amendments;
DROP TRIGGER journal_version_fence ON public.memory_document_versions;
DROP TRIGGER journal_prefix_fence ON public.memory_closing_prefixes;
DROP FUNCTION public.aidash_memory_erasure_fence();
DROP TRIGGER journal_projection_fence ON public.task_executions;
DROP FUNCTION public.aidash_erased_projection_fence();
