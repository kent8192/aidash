-- `threads.saved_topology` (one EntityRef) becomes `threads.playbooks` with
-- the Thread's record (contract section 3, #1497): a row that held one
-- reference says `{"use":"as_written","items":[that reference]}`. The Tenant
-- Configurator keeps its fixed bare string. The column was already renamed by
-- the typed operation before this asset runs.
-- The rows belong to every Tenant, so the rewrite opens Deployment Scope.
SET LOCAL aidash.scope = 'deployment';
