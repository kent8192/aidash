//! Application endpoint registration and access policies.
use super::serializers::management::ControlInput;
use super::views::management;
use crate::apps::identity::services::boundary::AccessBoundary;
use reinhardt::{ServerRouter, UnifiedRouter};

pub fn url_patterns() -> UnifiedRouter {
	UnifiedRouter::new().server(|server| {
		server
				.endpoint(super::views::lifecycle::live)
				.endpoint(super::views::lifecycle::ready)
				.endpoint(super::views::schema::document)
				.endpoint(management::state)
				.with_route_middleware(AccessBoundary::administered().with_visibility())
				.endpoint(management::openrouter_models)
				.with_route_middleware(AccessBoundary::administered().with_visibility())
				.endpoint(management::task_claim)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::task_runs)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::thread_runs)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::human_requests)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::run_get)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(super::views::external_agent_history::list)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(super::views::external_agent_history::get)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(super::views::external_agent_history::put)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::run_subnodes)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::subnode_dissolve)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::run_control)
				.with_route_middleware(
					AccessBoundary::authenticated()
						.with_visibility()
						.stops_work_unless(ControlInput::starts_work),
				)
				.endpoint(management::suspended_runs)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				// Resuming starts work, so it waits at the entrance (ADR 0121).
				.endpoint(management::suspended_runs_resume)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::run_decline_call)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::run_message)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::decide_completion_review)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::human_answer)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(super::views::external_agent_sign_in::challenge)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(super::views::external_agent_sign_in::callback)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::setting_answer)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::events)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::stream)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::run_inference_stream)
				.with_route_middleware(AccessBoundary::authenticated().with_visibility())
				.endpoint(management::health)
				.with_route_middleware(AccessBoundary::public())
				.endpoint(super::views::frontend::index)
				.endpoint(super::views::frontend::index_head)
				.endpoint(super::views::frontend::asset)
				.endpoint(super::views::frontend::asset_head)
	})
}

pub fn probe_url_patterns() -> ServerRouter {
	ServerRouter::new()
		.endpoint(super::views::lifecycle::live)
		.endpoint(super::views::lifecycle::ready)
}
