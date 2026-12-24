use super::super::{
	oidc::BrowserOrigin, serializers::execution_settings::TenantExecutionSettingsUpdate,
	services::tenant_administration::TenantAdministrations,
};
use crate::{authorization::identity::Actor, http::json::Json};
use reinhardt::{Depends, Path, Response, get, http::ViewResult, post, put};

#[get(
	"/api/tenants/{tenant}/execution-settings",
	name = "tenant-execution-settings",
	auth = "protected"
)]
pub async fn get(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.execution_settings(outside, actor, origin, tenant, None)
				.await,
		)
	}))
	.await
}

#[put(
	"/api/tenants/{tenant}/execution-settings",
	name = "tenant-execution-settings-update",
	auth = "protected"
)]
pub async fn update(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(update): Json<TenantExecutionSettingsUpdate>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.execution_settings(outside, actor, origin, tenant, Some(update))
				.await,
		)
	}))
	.await
}

#[get(
	"/api/tenants/{tenant}/goal-judge-model",
	name = "tenant-goal-judge-model",
	auth = "protected"
)]
pub async fn judge_get(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.goal_judge_model(outside, actor, origin, tenant, None)
				.await,
		)
	}))
	.await
}

#[put(
	"/api/tenants/{tenant}/goal-judge-model",
	name = "tenant-goal-judge-model-update",
	auth = "protected"
)]
pub async fn judge_update(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(update): Json<super::super::serializers::execution_settings::GoalJudgeModel>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.goal_judge_model(outside, actor, origin, tenant, Some(update))
				.await,
		)
	}))
	.await
}
#[get(
	"/api/tenants/{tenant}/conductor-model",
	name = "tenant-conductor-model",
	auth = "protected"
)]
pub async fn conductor_get(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.conductor_model(outside, actor, origin, tenant, None)
				.await,
		)
	}))
	.await
}

#[put(
	"/api/tenants/{tenant}/conductor-model",
	name = "tenant-conductor-model-update",
	auth = "protected"
)]
pub async fn conductor_update(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(update): Json<super::super::serializers::execution_settings::ConductorModel>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.conductor_model(outside, actor, origin, tenant, Some(update))
				.await,
		)
	}))
	.await
}

#[post(
	"/api/tenants/{tenant}/configurator/threads",
	name = "tenant-configurator-thread",
	auth = "protected"
)]
pub async fn configurator_thread(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<super::super::serializers::execution_settings::ConfiguratorThread>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.configurator_thread(outside, actor, origin, tenant, input)
					.await
			},
		))
		.await,
	)
}
