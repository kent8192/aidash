-- A paid dispatch counts against the budget of the whole Tenant, but a Workspace may
-- not read its siblings. This returns three sums and nothing else, for the Tenant of
-- the caller's scope: what the calls of the month hold and cost, and what the Tasks
-- open now keep for their Goal judges. It locks the Tenant first, so what is reserved
-- after the call and before the commit can't be missed by another Workspace.
CREATE FUNCTION public.aidash_tenant_month_spend(p_month_start timestamptz, p_month_end timestamptz)
RETURNS TABLE (
    reserved_nanocredits bigint,
    settled_nanocredits bigint,
    judge_headroom_nanocredits bigint
)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $spend$
#variable_conflict use_column
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
    tenant uuid := public.aidash_scope_tenant();
BEGIN
    IF tenant IS NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = 'WS001',
            MESSAGE = 'the spending of a Tenant is read in its own scope';
    END IF;
    PERFORM FROM public.tenants t WHERE t.id = tenant FOR UPDATE;
    PERFORM set_config('aidash.scope_mode', 'system', true);
    RETURN QUERY
        SELECT coalesce(sum(a.reserved_nanocredits) FILTER (WHERE a.settled_nanocredits IS NULL), 0)::bigint,
               coalesce(sum(a.settled_nanocredits), 0)::bigint,
               -- A Task may ask for any amount. Its Workspace counts for no more than it may
               -- spend, which bounds its judges too, so it can't take the rest of the budget
               -- from its siblings. A sum that is too large for a bigint fills the budget. It
               -- must not stop every call of the Tenant with an error.
               (SELECT least(coalesce(sum(kept.nanocredits), 0), 9223372036854775807)::bigint
                FROM (
                    SELECT least(sum(t.judge_headroom_nanocredits), w.monthly_budget_nanocredits) AS nanocredits
                    FROM public.tasks t
                    JOIN public.workspaces w ON w.id = t.workspace_id
                    WHERE w.tenant_id = tenant AND t.status IN ('active', 'waiting_for_human')
                    GROUP BY w.id
                ) AS kept)
        FROM public.inference_attempts a
        WHERE a.tenant_id = tenant AND a.created_at >= p_month_start AND a.created_at < p_month_end;
    PERFORM set_config('aidash.scope_mode', caller, true);
END
$spend$;
REVOKE ALL ON FUNCTION public.aidash_tenant_month_spend(timestamptz, timestamptz) FROM PUBLIC;
