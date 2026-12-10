// reinhardt-migration-source: 1
// Model state of 0244: the EXTERNAL_AGENT_SIGN_IN human request kind.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0245_external_agent_sign_in_state", "execution")
		.add_dependency("execution", "0244_external_agent_sign_in")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "human_requests".into(),
			constraint: Constraint::EnumDomain {
				name: "human_requests_kind_model_enum_check".into(),
				column: "kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("APPROVAL_REQUIRED".into()),
						ModelEnumValue::String("BROWSER_HANDOVER".into()),
						ModelEnumValue::String("CONFIRMATION".into()),
						ModelEnumValue::String("INFORMATION_REQUEST".into()),
						ModelEnumValue::String("MCP_CONNECTION".into()),
						ModelEnumValue::String("MCP_ELICITATION".into()),
						ModelEnumValue::String("QUESTION".into()),
						ModelEnumValue::String("SETTING_REQUEST".into()),
					],
				},
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "human_requests".into(),
			constraint: Constraint::EnumDomain {
				name: "human_requests_kind_model_enum_check".into(),
				column: "kind".into(),
				domain: FieldDomain::Enum {
					repr: ModelEnumRepr::String,
					values: vec![
						ModelEnumValue::String("APPROVAL_REQUIRED".into()),
						ModelEnumValue::String("BROWSER_HANDOVER".into()),
						ModelEnumValue::String("CONFIRMATION".into()),
						ModelEnumValue::String("EXTERNAL_AGENT_SIGN_IN".into()),
						ModelEnumValue::String("INFORMATION_REQUEST".into()),
						ModelEnumValue::String("MCP_CONNECTION".into()),
						ModelEnumValue::String("MCP_ELICITATION".into()),
						ModelEnumValue::String("QUESTION".into()),
						ModelEnumValue::String("SETTING_REQUEST".into()),
					],
				},
			},
		})
}
