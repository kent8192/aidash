-- #2016 PR 8 (ADR 0233): append-only handoff queue for Work Queue judgment
-- application through the Card Writer. Workers INSERT only without locking
-- `card_heads`; `card_id` is stored strictly as a routing hint with no FK to
-- `card_heads`. Uniqueness on `(tenant, item_task_id, item_attempt_id,
-- judge_generation)` prevents duplicate inserts independent of `receipt_key`.
--
-- Raw SQL (DDL the framework cannot express): tenant-scoped foreign keys,
-- uniqueness/CHECK constraints, partial indexes, and row level security.
SET LOCAL aidash.scope = 'deployment';

-- An arrival time the model leaves to the database.
ALTER TABLE public.card_judge_requests ALTER COLUMN created_at SET DEFAULT CURRENT_TIMESTAMP;

ALTER TABLE public.card_judge_requests
    ADD CONSTRAINT card_judge_requests_creator_run_fkey FOREIGN KEY (tenant, creator_run_id)
        REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT card_judge_requests_item_task_fkey FOREIGN KEY (tenant, item_task_id)
        REFERENCES public.tasks (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT card_judge_requests_generation_key
        UNIQUE (tenant, item_task_id, item_attempt_id, judge_generation),
    ADD CONSTRAINT card_judge_requests_logical_judgment_key
        UNIQUE (tenant, logical_judgment_id),
    ADD CONSTRAINT card_judge_requests_logical_id_nonempty
        CHECK (length(btrim(logical_judgment_id)) > 0),
    ADD CONSTRAINT card_judge_requests_paid_receipt
        CHECK (NOT is_paid OR (receipt_key IS NOT NULL AND receipt_identity IS NOT NULL)),
    ADD CONSTRAINT card_judge_requests_retry_intent
        CHECK (retry_intent IN ('crash_or_contention_recovery', 'malformed_output_retry')),
    ADD CONSTRAINT card_judge_requests_counts
        CHECK (attempts >= 0 AND failures >= 0 AND item_attempt_id >= 1 AND judge_generation >= 0 AND judge_round >= 0),
    ADD CONSTRAINT card_judge_requests_snapshot_object
        CHECK (jsonb_typeof(candidate_snapshot) = 'object'),
    ADD CONSTRAINT card_judge_requests_payload_object
        CHECK (jsonb_typeof(payload) = 'object');
ALTER TABLE public.card_judge_requests ADD CONSTRAINT card_judge_requests_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
CREATE INDEX card_judge_requests_card_order_idx ON public.card_judge_requests (card_id, created_at, id)
    WHERE applied_at IS NULL AND failed_at IS NULL;
CREATE INDEX card_judge_requests_waiting_cursor_idx ON public.card_judge_requests (tenant, card_id)
    WHERE applied_at IS NULL AND failed_at IS NULL;
CREATE INDEX card_judge_requests_failed_intervention_idx ON public.card_judge_requests (card_id, failed_at, id)
    WHERE failed_at IS NOT NULL AND intervention_routed_at IS NULL;
ALTER TABLE public.card_judge_requests ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.card_judge_requests FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.card_judge_requests AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
