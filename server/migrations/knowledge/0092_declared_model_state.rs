// reinhardt-migration-source: 1
// Model state only: the lookup tables of 0077, the default of 0086, and typed state columns.
// The database keeps what it has (#2262).

use reinhardt::db::migrations::FieldType;
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0092_declared_model_state", "knowledge")
		.add_operation(Operation::AlterColumn {
			table: "memory_document_reads".to_string(),
			column: "document_id".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("document_id", FieldType::Uuid)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_document_reads".to_string(),
			column: "revision".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("revision", FieldType::BigInteger)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(true)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_document_reads".to_string(),
			column: "run_id".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("run_id", FieldType::Uuid)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_document_reads".to_string(),
			column: "tenant".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("tenant", FieldType::Text)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_dreaming_routes".to_string(),
			column: "reconciliation_mode".to_string(),
			old_definition: Some(
				ColumnDefinition::new("reconciliation_mode", FieldType::Text)
					.with_not_null(true)
					.with_unique(false)
					.with_primary_key(false)
					.with_auto_increment(false)
					.with_default(Some("'enforce'".to_string()))
					.with_generated(None)
					.with_domain_option(None),
			),
			new_definition: ColumnDefinition::new("reconciliation_mode", FieldType::Text)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(false)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_remote_document_reads".to_string(),
			column: "document_id".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("document_id", FieldType::Uuid)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_remote_document_reads".to_string(),
			column: "grant_id".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("grant_id", FieldType::Uuid)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_remote_document_reads".to_string(),
			column: "revision".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("revision", FieldType::BigInteger)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(true)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_remote_document_reads".to_string(),
			column: "tenant".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("tenant", FieldType::Text)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_synonyms".to_string(),
			column: "tenant".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("tenant", FieldType::Text)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "memory_synonyms".to_string(),
			column: "term".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("term", FieldType::Text)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(true)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "memory_document_reads".to_string(),
			constraint: Constraint::ForeignKey {
				name: "memory_document_reads_run_id_fkey".to_string(),
				columns: vec!["tenant".to_string(), "run_id".to_string()],
				referenced_table: "task_executions".to_string(),
				referenced_columns: vec!["tenant".to_string(), "id".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "memory_document_reads".to_string(),
			constraint: Constraint::ForeignKey {
				name: "memory_document_reads_tenant_fkey".to_string(),
				columns: vec!["tenant".to_string()],
				referenced_table: "tenants".to_string(),
				referenced_columns: vec!["name".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "memory_remote_document_reads".to_string(),
			constraint: Constraint::ForeignKey {
				name: "memory_remote_document_reads_grant_id_fkey".to_string(),
				columns: vec!["tenant".to_string(), "grant_id".to_string()],
				referenced_table: "authorization_remote_grants".to_string(),
				referenced_columns: vec!["tenant".to_string(), "id".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "memory_remote_document_reads".to_string(),
			constraint: Constraint::ForeignKey {
				name: "memory_remote_document_reads_tenant_fkey".to_string(),
				columns: vec!["tenant".to_string()],
				referenced_table: "tenants".to_string(),
				referenced_columns: vec!["name".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "memory_synonyms".to_string(),
			constraint: Constraint::ForeignKey {
				name: "memory_synonyms_tenant_fkey".to_string(),
				columns: vec!["tenant".to_string()],
				referenced_table: "tenants".to_string(),
				referenced_columns: vec!["name".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_index_files".to_string(),
			constraint: Constraint::EnumDomain {
				name: "drive_index_files_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("indexed".to_string()),
						ModelEnumValue::String("not_indexed".to_string()),
						ModelEnumValue::String("pending".to_string()),
						ModelEnumValue::String("waiting".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_index_inputs".to_string(),
			constraint: Constraint::EnumDomain {
				name: "drive_index_inputs_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("indexed".to_string()),
						ModelEnumValue::String("not_indexed".to_string()),
						ModelEnumValue::String("pending".to_string()),
						ModelEnumValue::String("waiting".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_index_requests".to_string(),
			constraint: Constraint::EnumDomain {
				name: "drive_index_requests_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("access_lost".to_string()),
						ModelEnumValue::String("awaiting_confirmation".to_string()),
						ModelEnumValue::String("confirmed".to_string()),
						ModelEnumValue::String("declined".to_string()),
						ModelEnumValue::String("failed".to_string()),
						ModelEnumValue::String("pending".to_string()),
						ModelEnumValue::String("ready".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "embedding_attempts".to_string(),
			constraint: Constraint::EnumDomain {
				name: "embedding_attempts_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("approved".to_string()),
						ModelEnumValue::String("consumed".to_string()),
						ModelEnumValue::String("declined".to_string()),
						ModelEnumValue::String("reconciled".to_string()),
						ModelEnumValue::String("saved".to_string()),
						ModelEnumValue::String("sending".to_string()),
						ModelEnumValue::String("uncertain".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "memory_engine_jobs".to_string(),
			constraint: Constraint::EnumDomain {
				name: "memory_engine_jobs_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("blocked".to_string()),
						ModelEnumValue::String("complete".to_string()),
						ModelEnumValue::String("failed".to_string()),
						ModelEnumValue::String("pending".to_string()),
						ModelEnumValue::String("running".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "memory_model_attempts".to_string(),
			constraint: Constraint::EnumDomain {
				name: "memory_model_attempts_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("complete".to_string()),
						ModelEnumValue::String("pending".to_string()),
						ModelEnumValue::String("purged".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "semantic_remote_attempts".to_string(),
			constraint: Constraint::EnumDomain {
				name: "semantic_remote_attempts_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("ABORTED".to_string()),
						ModelEnumValue::String("COMPLETED".to_string()),
						ModelEnumValue::String("DISPATCHED".to_string()),
						ModelEnumValue::String("RESERVING".to_string()),
						ModelEnumValue::String("UNCERTAIN".to_string()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "semantic_remote_operations".to_string(),
			constraint: Constraint::EnumDomain {
				name: "semantic_remote_operations_state_model_enum_check".to_string(),
				column: "state".to_string(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("ACTIVE".to_string()),
						ModelEnumValue::String("CANCELLED".to_string()),
						ModelEnumValue::String("INVALIDATED".to_string()),
						ModelEnumValue::String("PAUSED".to_string()),
						ModelEnumValue::String("PENDING".to_string()),
						ModelEnumValue::String("READY".to_string()),
						ModelEnumValue::String("WAITING".to_string()),
					],
				},
			},
		})
		.add_dependency("knowledge", "0091_drive_index_relations")
		.atomic(true)
		.state_only(true)
}
