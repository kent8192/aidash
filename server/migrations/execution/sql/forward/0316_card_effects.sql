-- #1847 (ADR 0222): a team-wide stop queues its effects, one per row, in the
-- order the Journal emitted them. The stop applies each at once when its
-- member is free; the Card Writer applies the rest one per transaction. An
-- effect that kept failing stays, with `failed_at`, for diagnosis.
--
-- Raw SQL (DDL the framework cannot express): the tenant-scoped foreign key
-- and row level security.
SET LOCAL aidash.scope = 'deployment';

-- An arrival time the model leaves to the database.
ALTER TABLE public.card_effects ALTER COLUMN created_at SET DEFAULT CURRENT_TIMESTAMP;

ALTER TABLE public.card_effects
    ADD CONSTRAINT card_effects_threads_fkey FOREIGN KEY (tenant, card_id)
        REFERENCES public.threads (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    ADD CONSTRAINT card_effects_counts CHECK (attempts >= 0 AND failures >= 0 AND position >= 0),
    ADD CONSTRAINT card_effects_effect_object CHECK (jsonb_typeof(effect) = 'object');
ALTER TABLE public.card_effects ADD CONSTRAINT card_effects_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
CREATE INDEX card_effects_card_order_idx ON public.card_effects (card_id, created_at, position)
    WHERE failed_at IS NULL;
ALTER TABLE public.card_effects ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.card_effects FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.card_effects AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
