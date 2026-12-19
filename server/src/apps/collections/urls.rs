//! Versioned collections GraphQL endpoint registration (#1655).
use super::graphql;
use crate::apps::identity::services::boundary::AccessBoundary;
use reinhardt::UnifiedRouter;

pub fn url_patterns() -> UnifiedRouter {
	UnifiedRouter::new().server(|server| {
		server
			.endpoint(graphql::graphql)
			.with_route_middleware(AccessBoundary::authenticated().with_visibility())
	})
}
