-- A paid dispatch counts against the budget of the whole Tenant, but a Workspace may
-- not read its siblings. This returns three sums and nothing else, for the Tenant of
-- the caller's scope: what the calls of the month hold and cost, and what the Tasks
-- open now keep for their Goal judges. The turns of the Tenant Configurator count as
-- well (ADR 0292): it works in no Workspace, so only the Tenant pays for them. The
-- function locks the Tenant first, so what is reserved after the call and before the
-- commit can't be missed by another Workspace.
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
        SELECT (coalesce(sum(calls.reserved), 0) + max(turns.reserved))::bigint,
               (coalesce(sum(calls.settled), 0) + max(turns.settled))::bigint,
               -- A Task may ask for any amount. Its Workspace counts for no more than is left of
               -- its own budget, because its judges can't spend more either. The rest stays with
               -- its siblings. Without a budget nothing bounds it: `least` skips the NULL. A sum
               -- that is too large for a bigint fills the budget. It must not stop every call of
               -- the Tenant with an error.
               least(coalesce(sum(greatest(least(
                   judges.asked,
                   w.monthly_budget_nanocredits - coalesce(calls.reserved, 0) - coalesce(calls.settled, 0)
               ), 0)), 0), 9223372036854775807)::bigint
        FROM (
            SELECT coalesce(sum(m.reserved_nanocredits), 0) AS reserved,
                   coalesce(sum(m.settled_nanocredits), 0) AS settled
            FROM public.configurator_messages m
            WHERE m.tenant_id = tenant AND m.created_at >= p_month_start AND m.created_at < p_month_end
        ) AS turns
        LEFT JOIN public.workspaces w ON w.tenant_id = tenant
        LEFT JOIN (
            SELECT a.workspace_id,
                   sum(a.reserved_nanocredits) FILTER (WHERE a.settled_nanocredits IS NULL) AS reserved,
                   sum(a.settled_nanocredits) AS settled
            FROM public.inference_attempts a
            WHERE a.tenant_id = tenant AND a.created_at >= p_month_start AND a.created_at < p_month_end
            GROUP BY a.workspace_id
        ) AS calls ON calls.workspace_id = w.id
        CROSS JOIN LATERAL (
            SELECT coalesce(sum(t.judge_headroom_nanocredits), 0) AS asked
            FROM public.tasks t
            WHERE t.workspace_id = w.id AND t.status IN ('active', 'waiting_for_human')
        ) AS judges;
    PERFORM set_config('aidash.scope_mode', caller, true);
END
$spend$;
REVOKE ALL ON FUNCTION public.aidash_tenant_month_spend(timestamptz, timestamptz) FROM PUBLIC;
