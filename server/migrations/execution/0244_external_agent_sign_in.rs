// reinhardt-migration-source: 1
// External Agent OAuth loopback-relay sign-in request kind (ADR 0187).
// 0245 records the matching model state.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0244_external_agent_sign_in", "execution")
		.add_dependency("execution", "0243_external_agent_history_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "human_requests".into(),
			constraint: Constraint::Check {
				name: "human_requests_kind_check".into(),
				expression: "kind IN ('QUESTION','APPROVAL_REQUIRED','CONFIRMATION','INFORMATION_REQUEST','MCP_ELICITATION','MCP_CONNECTION','SETTING_REQUEST','BROWSER_HANDOVER')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "human_requests".into(),
			constraint: Constraint::Check {
				name: "human_requests_kind_check".into(),
				expression: "kind IN ('QUESTION','APPROVAL_REQUIRED','CONFIRMATION','INFORMATION_REQUEST','MCP_ELICITATION','MCP_CONNECTION','SETTING_REQUEST','BROWSER_HANDOVER','EXTERNAL_AGENT_SIGN_IN')".into(),
			},
		})
}
