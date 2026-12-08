// reinhardt-migration-source: 1
// A Throttle recorded on the Inference Attempt it refused (#1403): the HTTP
// status, the provider's `Retry-After` in milliseconds when it gave one, and
// when the refusal was recorded. A Work Queue reads these with the accepted
// attempts to scale. Database-only: the ORM model never sets them and the
// writers use Reinhardt Query.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0248_inference_attempt_throttle", "execution")
		.add_dependency("execution", "0247_invocation_unrecorded_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "inference_attempts".into(),
			column: ColumnDefinition::new("throttle_status", FieldType::Integer),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_attempts".into(),
			column: ColumnDefinition::new("retry_after_ms", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_attempts".into(),
			column: ColumnDefinition::new("throttled_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "inference_attempts".into(),
			name: "inference_attempts_throttled".into(),
			columns: vec!["tenant".into(), "throttled_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("throttle_status IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
