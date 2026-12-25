//! URL registration for Tenant Apps and App Placements REST endpoints (#1658).
use super::views;
use crate::apps::identity::services::boundary::AccessBoundary;
use reinhardt::UnifiedRouter;

pub fn url_patterns() -> UnifiedRouter {
	UnifiedRouter::new().server(|server| {
		server
			.endpoint(views::list_tenant_apps)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::install_marketplace)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::get_tenant_app)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::select_serving_version)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::open_trial)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::withdraw_version)
			.with_route_middleware(
				AccessBoundary::authenticated()
					.with_visibility()
					.stops_work(),
			)
			.endpoint(views::publish_version)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::take_in_listing)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::set_always_on)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::list_placements)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::create_placement)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::warm_placements)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::get_placement)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::update_placement)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::delete_placement)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::list_placement_audit)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::issue_ticket)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::pin_placement)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::unpin_placement)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::draft_duty)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(views::create_duty)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
	})
}
