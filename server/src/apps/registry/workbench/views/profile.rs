//! Native HTTP endpoints.
use crate::apps::registry::workbench::profile::TestProfiles;
use crate::apps::registry::workbench::serializers::profile::{
	ProfileInput, ProfilePageQuery, ProfileQuery,
};
use crate::authorization::identity::Actor;
use crate::http::json::Json;
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Query;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{get, put};

#[get(
	"/api/workbench/test-profiles",
	name = "workbench-test-profiles",
	auth = "protected"
)]
pub async fn list(
	#[inject] service: Depends<TestProfiles>,
	#[inject] actor: Actor,
	Query(query): Query<ProfileQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.list(outside, actor, query).await,
		))
		.await,
	)
}

#[get(
	"/api/workbench/test-profiles/{tenant}",
	name = "workbench-tenant-test-profiles",
	auth = "protected"
)]
pub async fn administered(
	#[inject] service: Depends<TestProfiles>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Query(query): Query<ProfilePageQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.administered(outside, actor, tenant, query.after)
				.await,
		)
	}))
	.await
}

#[put(
	"/api/workbench/test-profiles/{tenant}/{id}",
	name = "workbench-put-test-profile",
	auth = "protected"
)]
pub async fn put(
	#[inject] service: Depends<TestProfiles>,
	#[inject] actor: Actor,
	Path((tenant, id)): Path<(String, String)>,
	Json(input): Json<ProfileInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.put(outside, actor, (tenant, id), input).await)
	}))
	.await
}
