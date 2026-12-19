DROP TRIGGER journal_transition ON public.run_context_journals;
DROP FUNCTION public.aidash_journal_transition();
DROP TRIGGER journal_advance ON public.run_context_events;
DROP FUNCTION public.aidash_journal_advance();
DROP TRIGGER journal_phase ON public.task_executions;
DROP FUNCTION public.aidash_journal_phase();
