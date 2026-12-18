-- #1847: admitting an input to a Run locks the Run's inbox head, not the Run
-- row. The worker writes the Run row at every step, so senders used to queue
-- behind it or fail without waiting. The head is only a lock: a sender holds
-- it while it inserts the input, and the transactions that accept a model
-- response or end the Run take it before they check for newer inputs. Input
-- sequence numbers still come from the shared `run_inputs` sequence, and
-- whether the Run still takes input is still read from the Run.
--
-- Raw SQL (DDL the framework cannot express): the primary key that is also a
-- tenant-scoped foreign key, and row level security.
SET LOCAL aidash.scope = 'deployment';

ALTER TABLE public.run_inbox_heads
    ADD CONSTRAINT run_inbox_heads_task_executions_fkey FOREIGN KEY (tenant, run_id)
        REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT;
ALTER TABLE public.run_inbox_heads ADD CONSTRAINT run_inbox_heads_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
ALTER TABLE public.run_inbox_heads ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_inbox_heads FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.run_inbox_heads AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
