// reinhardt-migration-source: 1
// ADR 0239 fences physical blob deletion against publication outside
// transactions. Reservations name their purpose, owner and storage
// generation; catalogued blobs record the generation of their key; a durable
// deleting marker per (tenant, digest) excludes new reservations while a
// collector deletes one generation's object. Row policies and the backfill of
// existing reservations need raw SQL; everything else is typed.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0310_blob_deletion_fencing", "execution")
		.add_dependency("execution", "0309_merge_placement_and_cache")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "core_blob_uploads".into(),
			column: ColumnDefinition::new("purpose", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "core_blob_uploads".into(),
			column: ColumnDefinition::new("owner_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "core_blob_uploads".into(),
			column: ColumnDefinition::new("storage_generation", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "core_blobs".into(),
			column: ColumnDefinition::new("storage_generation", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "core_blob_deletions".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("deletion_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("storage_generation", FieldType::BigInteger),
				ColumnDefinition::new("size", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("catalogued", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("started_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("CURRENT_TIMESTAMP".to_owned())),
				ColumnDefinition::new("attempts", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "core_blob_deletions_pkey".into(),
					columns: vec!["tenant".into(), "digest".into()],
				},
				Constraint::ForeignKey {
					name: "core_blob_deletions_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::Restrict,
					deferrable: None,
				},
				Constraint::Check {
					name: "core_blob_deletions_generations".into(),
					expression: "deletion_generation > 0 \
						AND (storage_generation IS NULL OR storage_generation > 0)"
						.into(),
				},
				Constraint::Check {
					name: "core_blob_deletions_counts".into(),
					expression: "size >= 0 AND attempts >= 0".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0310_blob_deletion_fencing.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0310_blob_deletion_fencing.sql").into()),
		})
		.add_operation(Operation::AlterColumn {
			table: "core_blob_uploads".into(),
			column: "purpose".into(),
			old_definition: Some(ColumnDefinition::new("purpose", FieldType::Text)),
			new_definition: ColumnDefinition::new("purpose", FieldType::Text).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_blob_uploads".into(),
			constraint: Constraint::Check {
				name: "core_blob_uploads_purpose".into(),
				expression: "purpose IN ('object', 'tus', 'snapshot', 'checkpoint_tree', 'fold', \
					'stint_rebase', 'space_base')"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_blob_uploads".into(),
			constraint: Constraint::Check {
				name: "core_blob_uploads_tus_purpose".into(),
				expression: "(purpose = 'tus') = (tus_id IS NOT NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_blob_uploads".into(),
			// Staging reservations are leased, owned, digest-bound and pinned to
			// one storage generation from the start; legacy object and tus
			// reservations keep legacy keys.
			constraint: Constraint::Check {
				name: "core_blob_uploads_staging".into(),
				expression: "CASE WHEN purpose IN ('object', 'tus') \
					THEN owner_id IS NULL AND storage_generation IS NULL \
					ELSE owner_id IS NOT NULL AND digest IS NOT NULL \
						AND lease_until IS NOT NULL AND storage_generation IS NOT NULL AND storage_generation > 0 \
						AND tus_id IS NULL AND assembling IS NULL END"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_blobs".into(),
			constraint: Constraint::Check {
				name: "core_blobs_storage_generation".into(),
				expression: "storage_generation IS NULL OR storage_generation > 0".into(),
			},
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "core_blob_uploads".into(),
			name: "core_blob_uploads_owner".into(),
			columns: vec!["owner_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("owner_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "core_blob_deletions".into(),
			name: "core_blob_deletions_started".into(),
			columns: vec!["started_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// One Deployment-wide allocator: a generation is never reused, so a
		// delayed delete of generation g can never remove a newer publication.
		.add_operation(Operation::Sequence {
			operation: SequenceOperation::Create {
				definition: SequenceDefinition::new(
					SequenceKey::new("execution", "blob_storage_generations"),
					QualifiedName::new("core_blob_storage_generations"),
				),
			},
		})
}
