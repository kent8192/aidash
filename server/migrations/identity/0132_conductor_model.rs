// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0132_conductor_model", "identity")
		.add_dependency("identity", "0131_thread_card_defaults")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenants".into(),
			column: ColumnDefinition::new("conductor_model", FieldType::Jsonb),
			mysql_options: None,
		})
		// The models do not declare these check constraints, so recording them
		// as typed constraint operations would make makemigrations propose
		// dropping them. PostgreSQL check-constraint DDL has no typed operation
		// that the model state tracks; run it as DDL instead.
		.add_operation(Operation::RunSQL {
			sql: r#"
ALTER TABLE authorization_execution DROP CONSTRAINT authorization_execution_subject_chain_check;
ALTER TABLE authorization_execution ADD CONSTRAINT authorization_execution_subject_chain_check CHECK (cardinality(subject_chain) BETWEEN 2 AND 32 OR subject_chain = ARRAY[root_subject]);
ALTER TABLE authorization_task_origins DROP CONSTRAINT authorization_task_origins_subject_chain_check;
ALTER TABLE authorization_task_origins ADD CONSTRAINT authorization_task_origins_subject_chain_check CHECK (cardinality(subject_chain) BETWEEN 2 AND 32 OR subject_chain = ARRAY[root_subject]);
"#.into(),
			reverse_sql: Some(
				r#"
ALTER TABLE authorization_execution DROP CONSTRAINT authorization_execution_subject_chain_check;
ALTER TABLE authorization_execution ADD CONSTRAINT authorization_execution_subject_chain_check CHECK ((cardinality(subject_chain) >= 2) AND (cardinality(subject_chain) <= 32));
ALTER TABLE authorization_task_origins DROP CONSTRAINT authorization_task_origins_subject_chain_check;
ALTER TABLE authorization_task_origins ADD CONSTRAINT authorization_task_origins_subject_chain_check CHECK ((cardinality(subject_chain) >= 2) AND (cardinality(subject_chain) <= 32));
"#
				.into(),
			),
		})
}
