-- `threads.saved_topology` (one EntityRef) becomes `threads.playbooks` with
-- the Thread's record (contract section 3, #1497): a row that held one
-- reference says `{"use":"as_written","items":[that reference]}`. The Tenant
-- Configurator keeps its fixed bare string. The column was already renamed by
-- the typed operation before this asset runs.
-- The rows belong to every Tenant, so the rewrite opens Deployment Scope.
SET LOCAL aidash.scope = 'deployment';
UPDATE threads
SET playbooks = CASE
    WHEN playbooks IS NULL THEN NULL
    WHEN jsonb_typeof(playbooks) = 'string'
        AND playbooks #>> '{}' = 'tenant_configurator'
        THEN playbooks
    WHEN jsonb_typeof(playbooks) = 'object'
        AND playbooks ? 'id'
        AND playbooks ? 'version'
        THEN jsonb_build_object('use', 'as_written', 'items', jsonb_build_array(playbooks))
    ELSE NULL
END;
