-- ADR 0240: the Card-scoped Conductor Request ledger. The Card Writer holds
-- the Card's head row (card_heads) whenever it reads this row for a change,
-- so the row needs no lock protocol of its own.
--
-- Raw SQL (DDL the framework cannot express): the primary key that is also a
-- tenant-scoped foreign key, row level security, and the partial index the
-- 30-second Card sweep reads.
SET LOCAL aidash.scope = 'deployment';

ALTER TABLE public.conductor_request_ledgers
    ADD CONSTRAINT conductor_request_ledgers_threads_fkey FOREIGN KEY (tenant, card_id)
        REFERENCES public.threads (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT;
ALTER TABLE public.conductor_request_ledgers
    ADD CONSTRAINT conductor_request_ledgers_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
ALTER TABLE public.conductor_request_ledgers
    ADD CONSTRAINT conductor_request_ledgers_open_requests_check CHECK (open_requests >= 0);
CREATE INDEX conductor_request_ledgers_sweep
    ON public.conductor_request_ledgers (updated_at)
    WHERE open_requests > 0 OR owes_delivery;
ALTER TABLE public.conductor_request_ledgers ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.conductor_request_ledgers FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.conductor_request_ledgers AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
