//! Approval Mode and Approval Rule endpoints: a person's own, in one Tenant
//! (#411, ADR 0076). Every response describes one person's settings, so no
//! cache may keep it.
use super::super::{
	oidc::BrowserOrigin,
	serializers::approval_preferences::{
		NodeQuery, PreferencesUpdate, RuleInput, ThreadModeUpdate,
	},
	services::approval_preferences::ApprovalPreferences,
};
use crate::{authorization::identity::Actor, http::json::Json};
use reinhardt::{
	Depends, Path, Query, Response, StatusCode, delete, get, http::ViewResult, post, put,
};
use uuid::Uuid;

fn json<T: serde::Serialize>(result: crate::Result<T>) -> ViewResult<Response> {
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[get(
	"/api/tenants/{tenant}/approval-preferences/mine",
	name = "approval-preferences",
	auth = "protected"
)]
pub async fn preferences(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(query): Query<NodeQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		json(
			service
				.preferences(outside, actor, origin, tenant, query.node)
				.await,
		)
	}))
	.await
}

#[put(
	"/api/tenants/{tenant}/approval-preferences/mine",
	name = "approval-preferences-update",
	auth = "protected"
)]
pub async fn update_preferences(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(query): Query<NodeQuery>,
	Json(input): Json<PreferencesUpdate>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		json(
			service
				.update_preferences(outside, actor, origin, tenant, query.node, input)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/tenants/{tenant}/approval-rules/mine",
	name = "approval-rules",
	auth = "protected"
)]
pub async fn rules(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		json(service.rules(outside, actor, origin, tenant).await)
	}))
	.await
}

#[post(
	"/api/tenants/{tenant}/approval-rules/mine",
	name = "approval-rule-create",
	auth = "protected"
)]
pub async fn add_rule(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<RuleInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json_status(
			service
				.add_rule(outside, actor, origin, tenant, input)
				.await,
			StatusCode::CREATED,
		)
		.map(|r| r.with_header("Cache-Control", "no-store"))
	}))
	.await
}

#[delete(
	"/api/tenants/{tenant}/approval-rules/mine/{id}",
	name = "approval-rule-delete",
	auth = "protected"
)]
pub async fn delete_rule(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, id)): Path<(String, Uuid)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::status(
			service
				.delete_rule(outside, actor, origin, tenant, id)
				.await
				.map(|()| StatusCode::NO_CONTENT),
		)
	}))
	.await
}

#[get(
	"/api/tenants/{tenant}/subjects/{subject}/approval-settings",
	name = "approval-settings",
	auth = "protected"
)]
pub async fn settings_of(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, subject)): Path<(String, String)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		json(
			service
				.settings_of(outside, actor, origin, tenant, subject)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/threads/{thread}/approval-mode",
	name = "thread-approval-mode",
	auth = "protected"
)]
pub async fn thread_mode(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(thread): Path<Uuid>,
) -> ViewResult<Response> {
	json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.thread_mode(outside, actor, origin, thread).await,
		))
		.await,
	)
}

#[put(
	"/api/threads/{thread}/approval-mode",
	name = "thread-approval-mode-update",
	auth = "protected"
)]
pub async fn set_thread_mode(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(thread): Path<Uuid>,
	Json(input): Json<ThreadModeUpdate>,
) -> ViewResult<Response> {
	json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.set_thread_mode(outside, actor, origin, thread, input)
					.await
			},
		))
		.await,
	)
}

#[get(
	"/api/tenants/{tenant}/approval-decider",
	name = "approval-decider",
	auth = "protected"
)]
pub async fn decider(
	#[inject] service: Depends<ApprovalPreferences>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(query): Query<NodeQuery>,
) -> ViewResult<Response> {
	json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.decider(outside, actor, origin, tenant, query.node)
					.await
			},
		))
		.await,
	)
}
