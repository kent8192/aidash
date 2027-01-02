-- What the model calls of a Tenant that began in a month cost together. A Workspace may
-- not read its siblings, so this returns five sums and nothing else, for the Tenant of the
-- caller's scope. The turns of the Tenant Configurator count as well (ADR 0292): it works
-- in no Workspace. The columns are the fields of `Spending`, and the rules are those of
-- `Reservation::charge`, which decides the same for the calls of one Workspace. A sum that
-- is too large for a bigint is the largest one, as it is there.
CREATE FUNCTION public.aidash_tenant_month_spend(p_month_start timestamptz, p_month_end timestamptz)
RETURNS TABLE (
    spent_nanocredits bigint,
    unknown_cost_calls bigint,
    included_calls bigint,
    input_tokens bigint,
    output_tokens bigint
)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $spend$
#variable_conflict use_column
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
    tenant uuid := public.aidash_scope_tenant();
    most CONSTANT bigint := 9223372036854775807;
BEGIN
    IF tenant IS NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = 'WS001',
            MESSAGE = 'the spending of a Tenant is read in its own scope';
    END IF;
    PERFORM set_config('aidash.scope_mode', 'system', true);
    RETURN QUERY
        SELECT least(coalesce(sum(parts.spent), 0), most)::bigint,
               least(coalesce(sum(parts.unpriced), 0), most)::bigint,
               least(coalesce(sum(parts.included), 0), most)::bigint,
               least(coalesce(sum(parts.tokens_in), 0), most)::bigint,
               least(coalesce(sum(parts.tokens_out), 0), most)::bigint
        FROM (
            -- A call that may still be under way counts for nothing but its tokens.
            SELECT sum(a.settled_nanocredits) AS spent,
                   count(*) FILTER (WHERE a.payment = 'metered' AND a.outcome <> 'dispatched'
                                      AND a.settled_nanocredits IS NULL) AS unpriced,
                   count(*) FILTER (WHERE a.payment = 'included' AND a.outcome <> 'dispatched'
                                      AND a.settled_nanocredits IS NULL) AS included,
                   sum(a.input_tokens) AS tokens_in,
                   sum(a.output_tokens) AS tokens_out
            FROM public.inference_attempts a
            WHERE a.tenant_id = tenant AND a.created_at >= p_month_start AND a.created_at < p_month_end
            UNION ALL
            SELECT sum(m.spent_nanocredits), sum(m.unknown_cost_calls), sum(m.included_calls),
                   sum(m.input_tokens), sum(m.output_tokens)
            FROM public.configurator_messages m
            WHERE m.tenant_id = tenant AND m.created_at >= p_month_start AND m.created_at < p_month_end
        ) AS parts;
    PERFORM set_config('aidash.scope_mode', caller, true);
END
$spend$;
REVOKE ALL ON FUNCTION public.aidash_tenant_month_spend(timestamptz, timestamptz) FROM PUBLIC;
