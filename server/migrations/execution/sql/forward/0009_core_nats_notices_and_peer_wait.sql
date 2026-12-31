-- One counter across the database. All subsequent writers take the same transaction advisory
-- lock immediately before assigning numbers. The maintenance window has no live writers.
CREATE SEQUENCE public.aidash_stream_seq AS bigint CACHE 1;

-- Maintenance is the one time this owner must number rows across Workspaces. The
-- function exists only on this connection, runs as the invoker and restores the
-- previous scope on return. Every table stays under its normal forced policy.
CREATE FUNCTION pg_temp.backfill_workspace_streams() RETURNS void
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $backfill$
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
BEGIN
    PERFORM set_config('aidash.scope_mode', 'system', true);
    WITH ordered AS (
        SELECT id, row_number() OVER (PARTITION BY workspace_id, task_id ORDER BY created_at, id) AS n,
               row_number() OVER (ORDER BY created_at, id) AS stream
        FROM public.messages
    )
    UPDATE public.messages m SET task_seq = o.n, stream_seq = o.stream
    FROM ordered o WHERE m.id = o.id;

    -- A legacy approval stored its revision and announcement at the same instant.
    UPDATE public.messages m SET goal_revision = g.goal_revision
    FROM public.task_goal_revisions g
    WHERE m.board_kind = 'goal_revised' AND m.author_kind = 'system'
      AND (m.workspace_id, m.task_id, m.created_at) = (g.workspace_id, g.task_id, g.created_at);

    -- Preserve legacy individual recipients, including questions and mentions without explicit IDs.
    UPDATE public.run_notices n SET
        task_seq = m.task_seq,
        priority = CASE WHEN n.kind = 'goal_revised' THEN 'urgent' ELSE 'high' END
    FROM public.messages m
    WHERE (n.workspace_id, n.task_id, n.message_id) = (m.workspace_id, m.task_id, m.id);
    UPDATE public.run_notices SET delivery_state = 'presented' WHERE presented_at IS NOT NULL;

    -- Keep the old board_seen and retry_wait representations for rolling readers. A pending
    -- individual Notice is independent of the shared Board position.
    UPDATE public.task_runs r SET
        retry_wait_at = (r.context_state ->> 'retry_wait')::timestamptz,
        context_state = r.context_state || jsonb_build_object('board_cursor', COALESCE((
            SELECT m.task_seq FROM public.messages m
            WHERE m.workspace_id = r.workspace_id AND m.task_id = r.task_id
              AND m.id = (r.context_state -> 'board_seen' ->> 1)::uuid
        ), 0))
    WHERE r.context_state ->> 'retry_wait' IS NOT NULL OR r.context_state ->> 'board_seen' IS NOT NULL;

    WITH ordered AS (
        SELECT id, (SELECT count(*) FROM public.messages)
            + row_number() OVER (ORDER BY started_at, run_id, sequence, id) AS stream
        FROM public.run_activities
    )
    UPDATE public.run_activities a SET stream_seq = o.stream FROM ordered o WHERE a.id = o.id;
    PERFORM setval('public.aidash_stream_seq',
        (SELECT count(*) FROM public.messages) + (SELECT count(*) FROM public.run_activities) + 1, false);
    UPDATE public.tasks SET stream_seq = nextval('public.aidash_stream_seq');
    INSERT INTO public.task_state_events
        (id, workspace_id, task_id, stream_seq, status, current_goal_revision, recorded_at)
    SELECT id, workspace_id, id, stream_seq, status, current_goal_revision, updated_at FROM public.tasks;
    PERFORM set_config('aidash.scope_mode', caller, true);
END
$backfill$;
DO $verify_scope$
DECLARE
    previous_scope text := coalesce(current_setting('aidash.scope_mode', true), '');
BEGIN
    PERFORM pg_temp.backfill_workspace_streams();
    IF coalesce(current_setting('aidash.scope_mode', true), '') <> previous_scope THEN
        RAISE EXCEPTION 'Workspace backfill changed the caller scope';
    END IF;
END
$verify_scope$;
DROP FUNCTION pg_temp.backfill_workspace_streams();
