// reinhardt-migration-source: 1
// The physical PK includes the Agent version since 0208. The leader-pair CHECK remains database-owned, like the other Subnode constraints.

use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0212_conducted_members_state", "execution")
        .add_operation(Operation::AlterColumn {
            table: "subnode_members".to_string(),
            column: "agent_version".to_string(),
            old_definition: None,
            new_definition: ColumnDefinition::new("agent_version", FieldType::Text)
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
            table: "subnodes".to_string(),
            constraint: Constraint::Check {
                name: "subnodes_leader_pair".to_string(),
                expression: "(leader_agent_id IS NOT NULL AND leader_agent_version IS NOT NULL) OR (creator_agent_id = 'aidash.conductor' AND leader_agent_id IS NULL AND leader_agent_version IS NULL)"
                    .to_string(),
            },
        })
        .add_dependency("execution", "0211_question_recipient")
        .atomic(true)
        .with_initial(None)
        .state_only(true)
        .database_only(false)
}
