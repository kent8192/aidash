-- ADR 0271 reverse: tables drop with their constraints, indexes, and policies.

DROP POLICY tenant_isolation ON public.execution_completion_reviews;
DROP POLICY tenant_isolation ON public.execution_fold_verifications;

-- PostgreSQL wake function DDL is outside Reinhardt's typed operations.
-- Retain 0331's validation, retry floors and pause/cancellation precedence.
DO $migration$
DECLARE
    original text := pg_get_functiondef('public.aidash_wait_decodable(jsonb)'::regprocedure);
    revised text;
BEGIN
    revised := replace(original, $old$WHEN 'completion_review' THEN
                public.aidash_try_uuid(data->>'review_id') IS NOT NULL
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'reconciliation' THEN$old$, $new$WHEN 'reconciliation' THEN$new$);
    IF revised = original THEN RAISE EXCEPTION 'expected wake function branch missing'; END IF;
    EXECUTE revised;
END
$migration$;

-- PostgreSQL wake function DDL is outside Reinhardt's typed operations.
-- Retain 0331's validation, retry floors and pause/cancellation precedence.
DO $migration$
DECLARE
    original text := pg_get_functiondef('public.aidash_compute_task_execution_wake(uuid,uuid,text,text,bigint,jsonb,jsonb,jsonb,timestamptz)'::regprocedure);
    revised text;
BEGIN
    revised := replace(original, $old$ELSIF v_reason = 'completion_review' THEN
        v_immediate := EXISTS (
            SELECT 1 FROM public.execution_completion_reviews review
             WHERE review.id = public.aidash_try_uuid(v_data->>'review_id')
               AND review.run_id = p_id
               AND review.status IN ('approved', 'changes_requested', 'retired')
        );
    ELSIF v_reason = 'reconciliation' THEN$old$, $new$ELSIF v_reason = 'reconciliation' THEN$new$);
    IF revised = original THEN RAISE EXCEPTION 'expected wake function branch missing'; END IF;
    EXECUTE revised;
END
$migration$;
