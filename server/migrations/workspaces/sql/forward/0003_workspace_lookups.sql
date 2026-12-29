-- Both questions come before a Workspace is chosen, so no Workspace scope can
-- answer them. Each function reads across Workspaces for the length of one query,
-- returns only the rows of its argument and puts the caller's scope back. A
-- request therefore never holds the system scope itself.
CREATE FUNCTION public.aidash_identity_workspaces(person uuid)
RETURNS TABLE (
    id uuid,
    slug text,
    label text,
    kind text,
    owner_identity_id uuid,
    dreaming_enabled boolean,
    monthly_budget_nanocredits bigint,
    created_at timestamptz,
    updated_at timestamptz,
    role text,
    joined_at timestamptz
)
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $lookup$
#variable_conflict use_column
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
BEGIN
    PERFORM set_config('aidash.scope_mode', 'system', true);
    RETURN QUERY
        SELECT w.id, w.slug, w.label, w.kind, w.owner_identity_id, w.dreaming_enabled,
               w.monthly_budget_nanocredits, w.created_at, w.updated_at, m.role, m.created_at
        FROM public.workspace_members m
        JOIN public.workspaces w ON w.id = m.workspace_id
        WHERE m.identity_id = person
        ORDER BY w.kind, w.created_at, w.id;
    PERFORM set_config('aidash.scope_mode', caller, true);
END
$lookup$;

CREATE FUNCTION public.aidash_invitation_workspace(token_hash bytea) RETURNS uuid
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $lookup$
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
    workspace uuid;
BEGIN
    PERFORM set_config('aidash.scope_mode', 'system', true);
    SELECT i.workspace_id INTO workspace
    FROM public.workspace_invitations i
    WHERE i.token_hash = aidash_invitation_workspace.token_hash;
    PERFORM set_config('aidash.scope_mode', caller, true);
    RETURN workspace;
END
$lookup$;
