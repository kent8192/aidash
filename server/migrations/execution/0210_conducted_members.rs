// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0210_conducted_members", "execution")
		.add_dependency("execution", "0209_reopen_judge")
		.atomic(true)
		.add_operation(Operation::AlterColumn {
			table: "subnodes".into(),
			column: "leader_agent_id".into(),
			old_definition: Some(
				ColumnDefinition::new("leader_agent_id", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("leader_agent_id", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "subnodes".into(),
			column: "leader_agent_version".into(),
			old_definition: Some(
				ColumnDefinition::new("leader_agent_version", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("leader_agent_version", FieldType::Text),
			mysql_options: None,
		})

        .add_operation(Operation::AddConstraintDefinition {
            table:"subnodes".into(),
            constraint:Constraint::Check{name:"subnodes_leader_pair".into(),
                expression:"(leader_agent_id IS NOT NULL AND leader_agent_version IS NOT NULL) OR (creator_agent_id = 'aidash.conductor' AND leader_agent_id IS NULL AND leader_agent_version IS NULL)".into()},
        })
        .add_operation(Operation::DropConstraintDefinition {
            table:"subnode_members".into(),
            constraint:Constraint::PrimaryKey{name:"subnode_members_pkey".into(),columns: vec!["subnode_id".into(),"agent_id".into()]},
        })
        .add_operation(Operation::AddConstraintDefinition {
            table:"subnode_members".into(),
            constraint:Constraint::PrimaryKey{name:"subnode_members_pkey".into(),columns:vec!["subnode_id".into(),"agent_id".into(),"agent_version".into()]},
        })
}
