//! Application endpoint registration and access policies.
use super::views::{management, personal_agents, script_tools};
use crate::apps::identity::services::boundary::AccessBoundary;
use reinhardt::UnifiedRouter;

pub fn url_patterns() -> UnifiedRouter {
	UnifiedRouter::new().server(|server| {
		server
			.endpoint(personal_agents::create)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(personal_agents::documents)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(personal_agents::cancel_document)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(personal_agents::retry_document)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::registry_list)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::registry_versions)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::registry_get)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::source_revocations)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::secret_readiness)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::registry_create)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::import_playbook)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::mcp_tool_hint)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::skill_import)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::agent_plugin_import)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(management::agent_plugin_tools)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(script_tools::effects)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(script_tools::tests)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(script_tools::invocations)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(script_tools::try_script)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
	})
}
