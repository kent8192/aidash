// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0211_question_recipient", "execution")
		.add_dependency("execution", "0210_conducted_members")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "human_requests".into(),
			column: ColumnDefinition::new("participant_recipient", FieldType::Text),
			mysql_options: None,
		})
}
