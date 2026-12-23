-- The migration owner must see all tenants while the table is exclusively
-- locked. Reinhardt has no typed FORCE RLS or ranked backfill operation.
ALTER TABLE public.execution_layer_checkpoints NO FORCE ROW LEVEL SECURITY;
WITH ordered AS (
    SELECT id, row_number() OVER (PARTITION BY layer_id ORDER BY ended_at, id) - 1 AS position
    FROM public.execution_layer_checkpoints
)
UPDATE public.execution_layer_checkpoints AS c
SET stint_id = c.id, position = ordered.position,
    state = CASE c.state WHEN 'uploaded' THEN 'saved' WHEN 'network' THEN 'pending' ELSE c.state END,
    retry_at = CASE WHEN c.state IN ('network', 'pending') THEN c.retry_at END
FROM ordered WHERE ordered.id = c.id;
ALTER TABLE public.execution_layer_checkpoints FORCE ROW LEVEL SECURITY;
