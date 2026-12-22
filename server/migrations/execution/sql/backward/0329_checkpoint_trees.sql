ALTER TABLE public.execution_task_capacity_waits
	DROP CONSTRAINT execution_task_capacity_waits_checkpoint_fk;
-- Rollback-only preconditions, checked by constraints (which see every row
-- regardless of row policies) before the columns drop: an older binary
-- cannot parse a materialize command and would treat a version under
-- construction as published, so both must drain first. Reinhardt has no
-- typed reverse precondition.
ALTER TABLE public.execution_task_layer_commands ADD CONSTRAINT checkpoint_trees_commands_require_drain
	CHECK (command_kind = 'lifecycle');
ALTER TABLE public.execution_space_base_versions ADD CONSTRAINT checkpoint_trees_versions_require_drain
	CHECK (constructing_for IS NULL);
