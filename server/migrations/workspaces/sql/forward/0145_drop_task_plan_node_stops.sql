DROP POLICY tenant_isolation ON public.task_plan_node_stops;
ALTER TABLE public.task_plan_node_stops NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.task_plan_node_stops DISABLE ROW LEVEL SECURITY;
-- The RLS changes above hold ACCESS EXCLUSIVE through the atomic DROP.
-- Check every tenant, including those outside the migration session's scope.
DO $guard$
BEGIN
    IF EXISTS (SELECT FROM public.task_plan_node_stops WHERE confirmed_at IS NULL) THEN
        RAISE EXCEPTION 'Unconfirmed delegated Node stops remain. Drain and confirm them with the old workers before upgrading.';
    END IF;
END;
$guard$;
