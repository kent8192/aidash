-- Restore the required timestamp for every tenant before SET NOT NULL.
ALTER TABLE public.execution_layer_checkpoints NO FORCE ROW LEVEL SECURITY;
UPDATE public.execution_layer_checkpoints SET retry_at = ended_at WHERE retry_at IS NULL;
ALTER TABLE public.execution_layer_checkpoints FORCE ROW LEVEL SECURITY;
