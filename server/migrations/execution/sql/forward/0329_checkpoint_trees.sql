-- Deleting a pinned checkpoint only forgets the pin. The key also names the
-- Tenant (ADR 0040), which the wait must keep, and Reinhardt's typed foreign
-- key cannot limit SET NULL to one column.
ALTER TABLE public.execution_task_capacity_waits
	ADD CONSTRAINT execution_task_capacity_waits_checkpoint_fk
	FOREIGN KEY (tenant, checkpoint_id)
	REFERENCES public.execution_layer_checkpoints (tenant, id)
	ON DELETE SET NULL (checkpoint_id);
