//! Versioned collections GraphQL and streaming Drive content routes (#1655, #1866).
use super::{drive_content, graphql};
use crate::apps::identity::services::boundary::AccessBoundary;
use reinhardt::UnifiedRouter;

pub fn url_patterns() -> UnifiedRouter {
	UnifiedRouter::new().server(|server| {
		server
			.endpoint(graphql::graphql)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
			.endpoint(drive_content::drive_content)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
	})
}
