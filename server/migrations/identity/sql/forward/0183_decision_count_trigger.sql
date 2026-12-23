CREATE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.authorization_decision_counts
    FOR EACH STATEMENT WHEN (current_setting('aidash.transaction_control', true) IS DISTINCT FROM 'authority')
    EXECUTE FUNCTION public.atomic_write_guard();
