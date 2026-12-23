-- `threads.playbooks` becomes `threads.saved_topology` again (#1497). Only a
-- Thread that runs one Playbook as written has a saved-Topology form; an
-- adapted Thread, or one with several Playbooks, refuses the rollback. The
-- Tenant Configurator's fixed value stays as it was.
-- The rows belong to every Tenant, so the rewrite opens Deployment Scope.
SET LOCAL aidash.scope = 'deployment';
DO $$
BEGIN
    IF EXISTS (
        SELECT FROM threads
        WHERE jsonb_typeof(playbooks) = 'object'
          AND (
              COALESCE(playbooks ->> 'use', '') <> 'as_written'
              OR jsonb_array_length(COALESCE(playbooks -> 'items', '[]'::jsonb)) <> 1
          )
    ) THEN
        RAISE EXCEPTION 'an adapted Thread or one with several Playbooks cannot become a saved Topology';
    END IF;
END $$;
