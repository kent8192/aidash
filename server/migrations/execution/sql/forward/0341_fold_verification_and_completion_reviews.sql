-- ADR 0271: Serial Fold Verification and opt-in Completion Review gates.

ALTER TABLE public.execution_fold_verifications
    ALTER COLUMN created_at SET DEFAULT CURRENT_TIMESTAMP,
    ALTER COLUMN updated_at SET DEFAULT CURRENT_TIMESTAMP;

ALTER TABLE public.execution_fold_verifications
    ADD CONSTRAINT execution_fold_verifications_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name),
    ADD CONSTRAINT execution_fold_verifications_space_fkey FOREIGN KEY (tenant, scratch_space_id)
        REFERENCES public.scratch_spaces (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT execution_fold_verifications_task_fkey FOREIGN KEY (tenant, task_id)
        REFERENCES public.tasks (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT execution_fold_verifications_run_fkey FOREIGN KEY (tenant, run_id)
        REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT execution_fold_verifications_target_kind_check
        CHECK (target_kind IN ('space_base', 'task_layer')),
    ADD CONSTRAINT execution_fold_verifications_status_check
        CHECK (status IN ('verifying', 'passed', 'reconcile', 'escalated', 'held_unknown')),
    ADD CONSTRAINT execution_fold_verifications_failure_kind_check
        CHECK (failure_kind IS NULL OR failure_kind IN ('semantic_command', 'semantic_judge', 'merge_conflict', 'infrastructure', 'unknown_dispatch')),
    ADD CONSTRAINT execution_fold_verifications_attempt_check
        CHECK (attempt_count >= 1);

CREATE UNIQUE INDEX execution_fold_verifications_serial_uidx
    ON public.execution_fold_verifications (tenant, target_kind, target_id)
    WHERE status IN ('verifying', 'held_unknown');

CREATE UNIQUE INDEX execution_fold_verifications_replay_uidx
    ON public.execution_fold_verifications (tenant, judge_replay_key)
    WHERE judge_replay_key IS NOT NULL;

CREATE INDEX execution_fold_verifications_task_idx
    ON public.execution_fold_verifications (tenant, task_id, updated_at DESC);

ALTER TABLE public.execution_fold_verifications ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_fold_verifications FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_fold_verifications AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.execution_completion_reviews
    ALTER COLUMN created_at SET DEFAULT CURRENT_TIMESTAMP,
    ALTER COLUMN updated_at SET DEFAULT CURRENT_TIMESTAMP;

ALTER TABLE public.execution_completion_reviews
    ADD CONSTRAINT execution_completion_reviews_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name),
    ADD CONSTRAINT execution_completion_reviews_space_fkey FOREIGN KEY (tenant, scratch_space_id)
        REFERENCES public.scratch_spaces (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT execution_completion_reviews_thread_fkey FOREIGN KEY (tenant, thread_id)
        REFERENCES public.threads (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT execution_completion_reviews_task_fkey FOREIGN KEY (tenant, root_task_id)
        REFERENCES public.tasks (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT execution_completion_reviews_run_fkey FOREIGN KEY (tenant, run_id)
        REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT execution_completion_reviews_status_check
        CHECK (status IN ('pending', 'approved', 'changes_requested', 'conflict', 'verification_failed', 'retired')),
    ADD CONSTRAINT execution_completion_reviews_snapshot_object
        CHECK (outcome_snapshot IS NULL OR jsonb_typeof(outcome_snapshot) = 'object');

CREATE UNIQUE INDEX execution_completion_reviews_open_uidx
    ON public.execution_completion_reviews (tenant, thread_id)
    WHERE status IN ('pending', 'conflict', 'verification_failed');

CREATE INDEX execution_completion_reviews_node_pending_idx
    ON public.execution_completion_reviews (tenant, node, status, created_at)
    WHERE status IN ('pending', 'conflict', 'verification_failed');

ALTER TABLE public.execution_completion_reviews ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_completion_reviews FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_completion_reviews AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

CREATE UNIQUE INDEX execution_completion_reviews_attempt_uidx
    ON public.execution_completion_reviews (tenant, run_id, completion_key);

-- PostgreSQL wake function DDL is outside Reinhardt's typed operations.
-- Retain 0331's validation, retry floors and pause/cancellation precedence.
DO $migration$
DECLARE
    original text := pg_get_functiondef('public.aidash_wait_decodable(jsonb)'::regprocedure);
    revised text;
BEGIN
    revised := replace(original, $old$WHEN 'reconciliation' THEN$old$, $new$WHEN 'completion_review' THEN
                public.aidash_try_uuid(data->>'review_id') IS NOT NULL
                AND public.aidash_resume_decodable(data->'resume')
            WHEN 'reconciliation' THEN$new$);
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
    revised := replace(original, $old$ELSIF v_reason = 'reconciliation' THEN$old$, $new$ELSIF v_reason = 'completion_review' THEN
        v_immediate := EXISTS (
            SELECT 1 FROM public.execution_completion_reviews review
             WHERE review.id = public.aidash_try_uuid(v_data->>'review_id')
               AND review.run_id = p_id
               AND review.status IN ('approved', 'changes_requested', 'retired')
        );
    ELSIF v_reason = 'reconciliation' THEN$new$);
    IF revised = original THEN RAISE EXCEPTION 'expected wake function branch missing'; END IF;
    EXECUTE revised;
END
$migration$;
