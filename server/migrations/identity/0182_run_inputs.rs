// reinhardt-migration-source: 1
// Run Inputs and Publications (ADR 0218, #1733, #1729).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0182_run_inputs", "identity")
		.add_dependency("identity", "0181_merge_topology_and_model_relations")
		.add_dependency("execution", "0191_authorization_read_model_state")
		.atomic(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "authorization_run_reads".into(),
			constraint: Constraint::EnumDomain {
				name: "authorization_run_reads_resource_kind_model_enum_check".into(),
				column: "resource_kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("conversation".into()),
						ModelEnumValue::String("generation".into()),
						ModelEnumValue::String("message".into()),
						ModelEnumValue::String("run".into()),
						ModelEnumValue::String("task".into()),
						ModelEnumValue::String("workspace_events".into()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "authorization_run_reads".into(),
			constraint: Constraint::EnumDomain {
				name: "authorization_run_reads_resource_kind_model_enum_check".into(),
				column: "resource_kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("artifact".into()),
						ModelEnumValue::String("attachment".into()),
						ModelEnumValue::String("conversation".into()),
						ModelEnumValue::String("drive_file".into()),
						ModelEnumValue::String("generation".into()),
						ModelEnumValue::String("memory".into()),
						ModelEnumValue::String("message".into()),
						ModelEnumValue::String("run".into()),
						ModelEnumValue::String("task".into()),
						ModelEnumValue::String("workspace_events".into()),
					],
				},
			},
		})
		.add_operation(Operation::CreateTable {
			name: "authorization_run_inputs".into(),
			columns: vec![
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("resource_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("resource_kind", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true)
					.with_domain_option(Some(FieldDomain::Enum {
						repr: ModelEnumRepr::String,
						values: vec![
							ModelEnumValue::String("artifact".into()),
							ModelEnumValue::String("attachment".into()),
							ModelEnumValue::String("conversation".into()),
							ModelEnumValue::String("drive_file".into()),
							ModelEnumValue::String("generation".into()),
							ModelEnumValue::String("memory".into()),
							ModelEnumValue::String("message".into()),
							ModelEnumValue::String("run".into()),
							ModelEnumValue::String("task".into()),
							ModelEnumValue::String("workspace_events".into()),
						],
					})),
				ColumnDefinition::new("run_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("walk", FieldType::Text).with_not_null(true),
			],
			constraints: vec![
				Constraint::EnumDomain {
					name: "authorization_run_inputs_resource_kind_model_enum_check".into(),
					column: "resource_kind".into(),
					domain: FieldDomain::Enum {
						repr: ModelEnumRepr::String,
						values: vec![
							ModelEnumValue::String("artifact".into()),
							ModelEnumValue::String("attachment".into()),
							ModelEnumValue::String("conversation".into()),
							ModelEnumValue::String("drive_file".into()),
							ModelEnumValue::String("generation".into()),
							ModelEnumValue::String("memory".into()),
							ModelEnumValue::String("message".into()),
							ModelEnumValue::String("run".into()),
							ModelEnumValue::String("task".into()),
							ModelEnumValue::String("workspace_events".into()),
						],
					},
				},
				Constraint::ForeignKey {
					name: "authorization_run_inputs_tenant_root_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "authorization_publications".into(),
			columns: vec![
				ColumnDefinition::new("audience_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("audience_scope", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("producer_run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("resource_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("resource_kind", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true)
					.with_domain_option(Some(FieldDomain::Enum {
						repr: ModelEnumRepr::String,
						values: vec![
							ModelEnumValue::String("artifact".into()),
							ModelEnumValue::String("attachment".into()),
							ModelEnumValue::String("conversation".into()),
							ModelEnumValue::String("drive_file".into()),
							ModelEnumValue::String("generation".into()),
							ModelEnumValue::String("memory".into()),
							ModelEnumValue::String("message".into()),
							ModelEnumValue::String("run".into()),
							ModelEnumValue::String("task".into()),
							ModelEnumValue::String("workspace_events".into()),
						],
					})),
				ColumnDefinition::new("subnode_handoff", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
			],
			constraints: vec![
				Constraint::EnumDomain {
					name: "authorization_publications_resource_kind_model_enum_check".into(),
					column: "resource_kind".into(),
					domain: FieldDomain::Enum {
						repr: ModelEnumRepr::String,
						values: vec![
							ModelEnumValue::String("artifact".into()),
							ModelEnumValue::String("attachment".into()),
							ModelEnumValue::String("conversation".into()),
							ModelEnumValue::String("drive_file".into()),
							ModelEnumValue::String("generation".into()),
							ModelEnumValue::String("memory".into()),
							ModelEnumValue::String("message".into()),
							ModelEnumValue::String("run".into()),
							ModelEnumValue::String("task".into()),
							ModelEnumValue::String("workspace_events".into()),
						],
					},
				},
				Constraint::ForeignKey {
					name: "authorization_publications_tenant_root_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "authorization_run_inputs".into(),
			name: "authorization_run_inputs_resource_idx".into(),
			columns: vec![
				"tenant".into(),
				"resource_kind".into(),
				"resource_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "authorization_publications".into(),
			name: "authorization_publications_audience_idx".into(),
			columns: vec![
				"tenant".into(),
				"audience_scope".into(),
				"audience_id".into(),
				"created_at".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The models do not declare these CHECK constraints, so keep them in RunSQL
		// (matching identity/0132_conductor_model).
		.add_operation(Operation::RunSQL {
			sql: r#"
ALTER TABLE public.authorization_run_inputs ADD CONSTRAINT authorization_run_inputs_walk_check CHECK (walk IN ('producer', 'cut'));
ALTER TABLE public.authorization_publications ADD CONSTRAINT authorization_publications_audience_scope_check CHECK (audience_scope IN ('run', 'item', 'subnode', 'thread'));
"#
			.into(),
			reverse_sql: Some(
				r#"
ALTER TABLE public.authorization_publications DROP CONSTRAINT authorization_publications_audience_scope_check;
ALTER TABLE public.authorization_run_inputs DROP CONSTRAINT authorization_run_inputs_walk_check;
"#
				.into(),
			),
		})
		// Forced Tenant RLS requires PostgreSQL DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0182_run_inputs.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0182_run_inputs.sql").into()),
		})
}
