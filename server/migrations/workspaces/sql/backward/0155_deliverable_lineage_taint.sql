DROP POLICY tenant_isolation ON public.workspace_deliverable_lineage_events;
ALTER TABLE public.workspace_deliverable_lineage_events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_deliverable_lineage_events DISABLE ROW LEVEL SECURITY;

DROP INDEX public.workspace_deliverable_lineage_events_space_file_idx;
DROP INDEX public.workspace_deliverable_lineage_events_deliverable_idx;
DROP INDEX public.workspace_deliverable_lineage_events_replay_idx;
DROP INDEX public.workspace_deliverable_lineage_events_idem_uidx;

ALTER TABLE public.workspace_deliverable_lineage_events
    DROP CONSTRAINT workspace_deliverable_lineage_events_kind_check;

ALTER TABLE public.workspace_deliverable_lineage_events
    ALTER COLUMN seq DROP IDENTITY IF EXISTS;
