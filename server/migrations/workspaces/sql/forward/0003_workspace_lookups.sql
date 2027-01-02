-- No scope can answer these questions, because each comes before the scope that
-- would. Every function reads across Tenants for the length of one query, returns
-- only the rows of its argument and puts the caller's scope back. A request
-- therefore never holds the system scope itself.
--
-- They run with the owner's privileges, which row policies bind too, so a login needs
-- no more than the right to call one. `deploy/postgres/gateway-grants.sql` grants it.
CREATE FUNCTION public.aidash_identity_tenants(person uuid)
RETURNS TABLE (
    id uuid,
    slug text,
    label text,
    kind text,
    owner_identity_id uuid,
    mcp_clients_enabled boolean,
    separate_image_approver boolean,
    created_at timestamptz,
    updated_at timestamptz,
    role text,
    joined_at timestamptz
)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $lookup$
#variable_conflict use_column
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
BEGIN
    PERFORM set_config('aidash.scope_mode', 'system', true);
    RETURN QUERY
        SELECT t.id, t.slug, t.label, t.kind, t.owner_identity_id,
               t.mcp_clients_enabled, t.separate_image_approver,
               t.created_at, t.updated_at, m.role, m.joined_at
        FROM public.tenant_members m
        JOIN public.tenants t ON t.id = m.tenant_id
        WHERE m.identity_id = person
        ORDER BY t.kind, t.created_at, t.id;
    PERFORM set_config('aidash.scope_mode', caller, true);
END
$lookup$;

-- Within one Tenant, so it needs that Tenant's scope and answers nobody who isn't a
-- member. An Owner or Administrator also sees the Restricted Workspaces they
-- haven't joined, with `is_member` false: those they may run but not read (ADR 0285).
CREATE FUNCTION public.aidash_tenant_workspaces(person uuid)
RETURNS TABLE (
    id uuid,
    tenant_id uuid,
    slug text,
    label text,
    access_mode text,
    created_by uuid,
    dreaming_enabled boolean,
    network jsonb,
    created_at timestamptz,
    updated_at timestamptz,
    is_member boolean
)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $lookup$
#variable_conflict use_column
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
    tenant uuid := public.aidash_scope_tenant();
BEGIN
    IF tenant IS NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = 'WS001',
            MESSAGE = 'the Workspaces of a Tenant are listed in its own scope';
    END IF;
    PERFORM set_config('aidash.scope_mode', 'system', true);
    RETURN QUERY
        SELECT w.id, w.tenant_id, w.slug, w.label, w.access_mode, w.created_by, w.dreaming_enabled,
               w.network, w.created_at, w.updated_at, readable.is_member
        FROM public.tenant_members m
        JOIN public.tenants t ON t.id = m.tenant_id
        JOIN public.workspaces w ON w.tenant_id = m.tenant_id
        CROSS JOIN LATERAL (
            SELECT t.kind = 'personal' OR w.access_mode = 'open' OR EXISTS (
                SELECT FROM public.workspace_members joined
                WHERE joined.workspace_id = w.id AND joined.identity_id = m.identity_id
            ) AS is_member
        ) AS readable
        WHERE m.tenant_id = tenant AND m.identity_id = person
          AND (readable.is_member OR m.role IN ('owner', 'admin'))
        ORDER BY w.created_at, w.id;
    PERFORM set_config('aidash.scope_mode', caller, true);
END
$lookup$;

CREATE FUNCTION public.aidash_invitation_tenant(token_hash bytea) RETURNS uuid
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $lookup$
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
    tenant uuid;
BEGIN
    PERFORM set_config('aidash.scope_mode', 'system', true);
    SELECT i.tenant_id INTO tenant
    FROM public.tenant_invitations i
    WHERE i.token_hash = aidash_invitation_tenant.token_hash;
    PERFORM set_config('aidash.scope_mode', caller, true);
    RETURN tenant;
END
$lookup$;

-- A request path, a webhook and an Egress call name only the Workspace.
CREATE FUNCTION public.aidash_workspace_tenant(workspace uuid) RETURNS uuid
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $lookup$
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
    tenant uuid;
BEGIN
    PERFORM set_config('aidash.scope_mode', 'system', true);
    SELECT w.tenant_id INTO tenant FROM public.workspaces w WHERE w.id = workspace;
    PERFORM set_config('aidash.scope_mode', caller, true);
    RETURN tenant;
END
$lookup$;

REVOKE ALL ON FUNCTION
    public.aidash_identity_tenants(uuid),
    public.aidash_tenant_workspaces(uuid),
    public.aidash_invitation_tenant(bytea),
    public.aidash_workspace_tenant(uuid)
FROM PUBLIC;
