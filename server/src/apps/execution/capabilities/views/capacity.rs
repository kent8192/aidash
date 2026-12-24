//! Deployment Administrators' capacity limits: Tenant storage and the Scratch
//! Space ceiling, for the Deployment and per Tenant (#1168 decisions 1–4).
use crate::{
	apps::execution::{
		capabilities::serializers::capacity::{CapacityLimitsInput, CapacityLimitsRemoved},
		repositories::capacity_limits,
	},
	authorization::identity::Actor,
	capabilities::endpoints::CapabilitiesManagement,
	http::json::Json,
};
use reinhardt::{Depends, Path, Response, delete, get, http::ViewResult, put};

#[get("/api/capacity-limits", name = "capacity-limits", auth = "protected")]
pub async fn list(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| capacity_limits::list(outside, &service.runtime.store, &actor).await,
		))
		.await,
	)
}

#[get(
	"/api/deployment/outages",
	name = "deployment-outages",
	auth = "protected"
)]
pub async fn outages(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
) -> ViewResult<Response> {
	if !matches!(actor, Actor::DeploymentAdministrator) {
		return crate::http::json::<Vec<super::super::serializers::capacity::OutageRow>>(Err(
			crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ActorNotAllowed),
		));
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::apps::execution::repositories::outages::list(
					outside,
					&service.runtime.store.pool,
					aidash_application::tenancy::DeploymentScopeReason::DeploymentAdministratorList,
				)
				.await
			},
		))
		.await,
	)
}

#[get(
	"/api/deployment/allocations",
	name = "deployment-allocations",
	auth = "protected"
)]
pub async fn allocations(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
) -> ViewResult<Response> {
	use super::super::serializers::capacity::AllocationHealth;
	use aidash_application::ports::capabilities::runner::RunnerTransport;
	crate::http::json::<Vec<AllocationHealth>>(
		async {
			if !matches!(actor, Actor::DeploymentAdministrator) {
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let store = &service.runtime.store;
			if store.capabilities.0.runner.is_none() {
				return Ok(Vec::new());
			}
			let runner = crate::bootstrap::operation_runner(store)?;
			Ok(serde_json::from_value(
				crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
					async |outside| {
						runner
							.request(outside, "GET", "/v2/allocations", None)
							.await
					},
				))
				.await?,
			)?)
		}
		.await,
	)
}

#[put(
	"/api/capacity-limits/deployment",
	name = "capacity-limits-deployment",
	auth = "protected"
)]
pub async fn set_deployment(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	#[inject] origin: Option<crate::dashboard_auth::BrowserOrigin>,
	Json(input): Json<CapacityLimitsInput>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				capacity_limits::set(
					outside,
					&service.runtime.store,
					&actor,
					origin.as_ref(),
					None,
					input,
				)
				.await
			},
		))
		.await,
	)
}

#[put(
	"/api/capacity-limits/tenants/{tenant}",
	name = "capacity-limits-tenant",
	auth = "protected"
)]
pub async fn set_tenant(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	#[inject] origin: Option<crate::dashboard_auth::BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<CapacityLimitsInput>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				capacity_limits::set(
					outside,
					&service.runtime.store,
					&actor,
					origin.as_ref(),
					Some(&tenant),
					input,
				)
				.await
			},
		))
		.await,
	)
}

#[delete(
	"/api/capacity-limits/tenants/{tenant}",
	name = "capacity-limits-tenant-remove",
	auth = "protected"
)]
pub async fn remove_tenant(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	#[inject] origin: Option<crate::dashboard_auth::BrowserOrigin>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				capacity_limits::remove(
					outside,
					&service.runtime.store,
					&actor,
					origin.as_ref(),
					&tenant,
				)
				.await
			},
		))
		.await
		.map(|()| CapacityLimitsRemoved { removed: true }),
	)
}
