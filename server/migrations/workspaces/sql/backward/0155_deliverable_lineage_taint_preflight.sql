-- The older schema has no place for a closed-Root correction or a confirmed
-- taint: it would reject the Task and release what the taint holds. Refuse
-- before any DDL runs. The guard reads every Tenant.
SET LOCAL aidash.scope = 'deployment';
DO $$
BEGIN
 IF EXISTS(
  SELECT 1 FROM public.tasks WHERE requirements ? 'corrects_closed_root_deliverable'
 ) THEN
  RAISE EXCEPTION 'workspaces 0155_deliverable_lineage_taint cannot be reversed: Tasks correct a closed Thread'
   USING ERRCODE = '55000';
 END IF;
 IF EXISTS(
  SELECT 1 FROM public.workspace_deliverable_lineage_events WHERE event_kind = 'taint'
 ) THEN
  RAISE EXCEPTION 'workspaces 0155_deliverable_lineage_taint cannot be reversed: confirmed Deliverable Taints exist'
   USING ERRCODE = '55000';
 END IF;
END $$;
