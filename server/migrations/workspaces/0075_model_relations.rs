// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0075_model_relations", "workspaces")
		.add_dependency("workspaces", "0074_task_outcome")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "channel_attachments".into(),
			constraint: Constraint::ForeignKey {
				name: "channel_attachments_object_fkey".into(),
				columns: vec!["tenant".into(), "object_id".into()],
				referenced_table: "core_objects".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "channel_attachments".into(),
			constraint: Constraint::ForeignKey {
				name: "channel_attachments_wav_object_fkey".into(),
				columns: vec!["tenant".into(), "wav_object_id".into()],
				referenced_table: "core_objects".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "conversations".into(),
			constraint: Constraint::ForeignKey {
				name: "conversations_scratch_space_fkey".into(),
				columns: vec!["tenant".into(), "scratch_space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "conversations".into(),
			constraint: Constraint::ForeignKey {
				name: "conversations_scratch_space_fkey".into(),
				columns: vec!["tenant".into(), "scratch_space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::ForeignKey {
				name: "duties_thread_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_bookings".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_bookings_thread_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_bookings".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_bookings_trigger_fkey".into(),
				columns: vec!["tenant".into(), "trigger_id".into()],
				referenced_table: "duty_triggers".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_events_duty_fkey".into(),
				columns: vec!["tenant".into(), "duty_id".into()],
				referenced_table: "duties".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_events_thread_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_script_runs".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_script_runs_duty_fkey".into(),
				columns: vec!["tenant".into(), "duty_id".into()],
				referenced_table: "duties".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_script_versions".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_script_versions_duty_fkey".into(),
				columns: vec!["tenant".into(), "duty_id".into()],
				referenced_table: "duties".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_ticks".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_ticks_thread_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_ticks".into(),
			constraint: Constraint::ForeignKey {
				name: "schedule_ticks_schedule_fkey".into(),
				columns: vec!["tenant".into(), "duty_id".into()],
				referenced_table: "duties".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_triggers_duty_fkey".into(),
				columns: vec!["tenant".into(), "duty_id".into()],
				referenced_table: "duties".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_triggers_source_fkey".into(),
				columns: vec!["tenant".into(), "source_duty_id".into()],
				referenced_table: "duties".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_triggers_thread_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "message_file_versions".into(),
			constraint: Constraint::ForeignKey {
				name: "message_file_versions_message_fkey".into(),
				columns: vec!["tenant".into(), "message_id".into()],
				referenced_table: "messages".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "scratch_space_members".into(),
			constraint: Constraint::ForeignKey {
				name: "scratch_space_members_space_fkey".into(),
				columns: vec!["tenant".into(), "space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "threads".into(),
			constraint: Constraint::ForeignKey {
				name: "threads_scratch_space_fkey".into(),
				columns: vec!["tenant".into(), "scratch_space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "threads".into(),
			constraint: Constraint::ForeignKey {
				name: "threads_scratch_space_fkey".into(),
				columns: vec!["tenant".into(), "scratch_space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
}
