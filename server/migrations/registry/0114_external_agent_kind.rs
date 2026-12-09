// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0114_external_agent_kind", "registry")
		.add_dependency("registry", "0113_task_plan_tools")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::Check {
				name: "registry_kind_check".into(),
				expression: "kind IN ('agent','bundle','cluster','decider','embedding','external_service','memory','model','node','reranker','skill','source','tokenizer','tool','topology')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::Check {
				name: "registry_kind_check".into(),
				expression: "kind IN ('agent','bundle','cluster','decider','embedding','external_agent','external_service','memory','model','node','reranker','skill','source','tokenizer','tool','topology')".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::EnumDomain {
				name: "registry_kind_model_enum_check".into(),
				column: "kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("agent".into()),
						ModelEnumValue::String("bundle".into()),
						ModelEnumValue::String("cluster".into()),
						ModelEnumValue::String("decider".into()),
						ModelEnumValue::String("embedding".into()),
						ModelEnumValue::String("external_service".into()),
						ModelEnumValue::String("memory".into()),
						ModelEnumValue::String("model".into()),
						ModelEnumValue::String("node".into()),
						ModelEnumValue::String("reranker".into()),
						ModelEnumValue::String("skill".into()),
						ModelEnumValue::String("source".into()),
						ModelEnumValue::String("tokenizer".into()),
						ModelEnumValue::String("tool".into()),
						ModelEnumValue::String("topology".into()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "registry".into(),
			constraint: Constraint::EnumDomain {
				name: "registry_kind_model_enum_check".into(),
				column: "kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("agent".into()),
						ModelEnumValue::String("bundle".into()),
						ModelEnumValue::String("cluster".into()),
						ModelEnumValue::String("decider".into()),
						ModelEnumValue::String("embedding".into()),
						ModelEnumValue::String("external_agent".into()),
						ModelEnumValue::String("external_service".into()),
						ModelEnumValue::String("memory".into()),
						ModelEnumValue::String("model".into()),
						ModelEnumValue::String("node".into()),
						ModelEnumValue::String("reranker".into()),
						ModelEnumValue::String("skill".into()),
						ModelEnumValue::String("source".into()),
						ModelEnumValue::String("tokenizer".into()),
						ModelEnumValue::String("tool".into()),
						ModelEnumValue::String("topology".into()),
					],
				},
			},
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0114_external_agent_kind.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0114_external_agent_kind.sql").into()),
		})
}
