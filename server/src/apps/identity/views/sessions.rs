//! Native HTTP endpoints.
use crate::apps::identity::oidc::{BrowserOrigin, DashboardSessions};
use crate::apps::identity::serializers::oidc::{
	AdminIdentityPage, AdminMappingPage, Approval, BackchannelLogout, CallbackQuery,
	DeploymentAdministratorGrantInput, LoginDiscovery, LoginQuery, MappingRevision,
};
use crate::http::json::Json;
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Query;
use reinhardt::Request;
use reinhardt::Response;
use reinhardt::di::params::Form;
use reinhardt::http::ViewResult;
use reinhardt::{get, post};
use uuid::Uuid;

#[get("/auth/config", name = "sessions-configuration", auth = "public")]
pub async fn configuration(#[inject] service: Depends<DashboardSessions>) -> ViewResult<Response> {
	crate::http::json(service.configuration().await)
}

#[get("/auth/login", name = "sessions-login", auth = "public")]
pub async fn login(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
	Query(query): Query<LoginQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(service.login(outside, request.headers, query).await)
	}))
	.await
}

#[post("/auth/login", name = "sessions-login-discovery", auth = "public")]
pub async fn login_discovery(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
	Form(input): Form<LoginDiscovery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		let f = &service.runtime;
		crate::http::response(match &f.config.sign_in {
			Some(sign_in) => sign_in.discover(outside, f, request.headers, input).await,
			None => Err(crate::Error::Unauthorized),
		})
	}))
	.await
}

#[get("/auth/callback", name = "sessions-callback", auth = "public")]
pub async fn callback(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
	Query(query): Query<CallbackQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(service.callback(outside, request.headers, query).await)
	}))
	.await
}

#[get("/auth/session", name = "sessions-session-info", auth = "public")]
pub async fn session_info(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(service.session_info(outside, request.headers).await)
	}))
	.await
}

#[get(
	"/auth/registration",
	name = "sessions-registration-status",
	auth = "public"
)]
pub async fn registration_status(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(service.registration_status(outside, request.headers).await)
	}))
	.await
}

#[post(
	"/auth/registration",
	name = "sessions-registration-create",
	auth = "public"
)]
pub async fn registration_create(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.registration_create(outside, request.headers).await)
	}))
	.await
}

#[get(
	"/api/dashboard/registrations",
	name = "sessions-admin-registrations",
	auth = "protected"
)]
pub async fn admin_registrations(
	#[inject] service: Depends<DashboardSessions>,
	Query(page): Query<AdminMappingPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.admin_registrations(outside, page).await)
	}))
	.await
}

#[get(
	"/api/dashboard/identities/{id}",
	name = "sessions-admin-identity",
	auth = "protected"
)]
pub async fn admin_identity(
	#[inject] service: Depends<DashboardSessions>,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.admin_identity(outside, id).await)
	}))
	.await
}

#[post(
	"/api/dashboard/identities/{id}/restore",
	name = "sessions-admin-restore-identity",
	auth = "protected"
)]
pub async fn admin_restore_identity(
	#[inject] service: Depends<DashboardSessions>,
	#[inject] actor: Option<BrowserOrigin>,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::status(service.admin_restore_identity(outside, actor, id).await)
	}))
	.await
}

#[post(
	"/api/dashboard/identities/{id}/display-erasure",
	name = "sessions-admin-erase-display",
	auth = "protected"
)]
pub async fn admin_erase_display(
	#[inject] service: Depends<DashboardSessions>,
	#[inject] actor: Option<BrowserOrigin>,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.admin_erase_display(outside, actor, id).await)
	}))
	.await
}

#[get(
	"/api/dashboard/identities",
	name = "sessions-admin-identities",
	auth = "protected"
)]
pub async fn admin_identities(
	#[inject] service: Depends<DashboardSessions>,
	Query(page): Query<AdminIdentityPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.admin_identities(outside, page).await)
	}))
	.await
}

#[get(
	"/api/dashboard/mappings",
	name = "sessions-admin-mappings",
	auth = "protected"
)]
pub async fn admin_mappings(
	#[inject] service: Depends<DashboardSessions>,
	Query(page): Query<AdminMappingPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.admin_mappings(outside, page).await)
	}))
	.await
}

#[post(
	"/api/dashboard/registrations/{id}/approve",
	name = "sessions-admin-approve",
	auth = "protected"
)]
pub async fn admin_approve(
	#[inject] service: Depends<DashboardSessions>,
	#[inject] actor: Option<BrowserOrigin>,
	Path(id): Path<Uuid>,
	Json(input): Json<Approval>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.admin_approve(outside, actor, id, input).await)
	}))
	.await
}

#[post(
	"/api/dashboard/registrations/{id}/reject",
	name = "sessions-admin-reject",
	auth = "protected"
)]
pub async fn admin_reject(
	#[inject] service: Depends<DashboardSessions>,
	#[inject] actor: Option<BrowserOrigin>,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.admin_reject(outside, actor, id).await)
	}))
	.await
}

#[post(
	"/api/dashboard/identities/{id}/deployment-administrator-grant",
	name = "sessions-deployment-administrator-grant",
	auth = "protected"
)]
pub async fn deployment_administrator_grant(
	#[inject] service: Depends<DashboardSessions>,
	#[inject] actor: Option<BrowserOrigin>,
	Path(id): Path<Uuid>,
	Json(input): Json<DeploymentAdministratorGrantInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.deployment_administrator_grant(outside, actor, id, input)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/dashboard/deployment-administrator-grants",
	name = "sessions-deployment-administrator-grants",
	auth = "protected"
)]
pub async fn deployment_administrator_grants(
	#[inject] service: Depends<DashboardSessions>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.deployment_administrator_grants(outside).await)
	}))
	.await
}

#[post(
	"/api/dashboard/mappings/{id}/disable",
	name = "sessions-admin-disable-mapping",
	auth = "protected"
)]
pub async fn admin_disable_mapping(
	#[inject] service: Depends<DashboardSessions>,
	#[inject] actor: Option<BrowserOrigin>,
	Path(id): Path<Uuid>,
	Json(input): Json<MappingRevision>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::status(
			service
				.admin_disable_mapping(outside, actor, id, input)
				.await,
		)
	}))
	.await
}

#[post("/auth/logout", name = "sessions-logout", auth = "public")]
pub async fn logout(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(service.logout(outside, request.headers).await)
	}))
	.await
}

#[post("/auth/activity", name = "sessions-activity", auth = "public")]
pub async fn activity(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::status(service.activity(outside, request.headers).await)
	}))
	.await
}

#[post("/auth/logout-all", name = "sessions-logout-all", auth = "public")]
pub async fn logout_all(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(service.logout_all(outside, request.headers).await)
	}))
	.await
}

#[post(
	"/auth/backchannel-logout",
	name = "sessions-backchannel-logout",
	auth = "public"
)]
pub async fn backchannel_logout(
	#[inject] service: Depends<DashboardSessions>,
	Form(body): Form<BackchannelLogout>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::status(service.backchannel_logout(outside, body).await)
	}))
	.await
}
