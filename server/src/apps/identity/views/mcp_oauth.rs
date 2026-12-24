//! Endpoints of the MCP client authorization server and the `/mcp` challenge
//! (#1207, ADR 0166).
use crate::apps::identity::{
	repositories::mcp_oauth, serializers::mcp_oauth::*, services::oidc::DashboardSessions,
};
use reinhardt::di::params::Form;
use reinhardt::http::ViewResult;
use reinhardt::{Depends, Path, Query, Request, Response, StatusCode, delete, get, post};
use uuid::Uuid;

fn public_json<T: serde::Serialize>(result: crate::Result<T>) -> ViewResult<Response> {
	crate::http::json(result).map(|response| {
		response
			.with_header("Access-Control-Allow-Origin", "*")
			.with_header("Cache-Control", "no-store")
	})
}

#[get(
	"/.well-known/oauth-authorization-server",
	name = "mcp-authorization-server-metadata",
	auth = "public"
)]
pub async fn authorization_server(
	#[inject] service: Depends<DashboardSessions>,
) -> ViewResult<Response> {
	public_json(mcp_oauth::authorization_server_metadata(&service.runtime))
}

#[get(
	"/.well-known/oauth-protected-resource/mcp",
	name = "mcp-protected-resource-metadata",
	auth = "public"
)]
pub async fn protected_resource(
	#[inject] service: Depends<DashboardSessions>,
) -> ViewResult<Response> {
	public_json(mcp_oauth::protected_resource_metadata(&service.runtime))
}

#[get(
	"/.well-known/oauth-protected-resource",
	name = "mcp-protected-resource-metadata-root",
	auth = "public"
)]
pub async fn protected_resource_root(
	#[inject] service: Depends<DashboardSessions>,
) -> ViewResult<Response> {
	public_json(mcp_oauth::protected_resource_metadata(&service.runtime))
}

#[get("/oauth/authorize", name = "mcp-authorize", auth = "public")]
pub async fn authorize(
	#[inject] service: Depends<DashboardSessions>,
	Query(input): Query<AuthorizeQuery>,
) -> ViewResult<Response> {
	crate::http::response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| mcp_oauth::authorize(outside, &service.runtime, input).await,
		))
		.await,
	)
}

#[get("/oauth/consent", name = "mcp-consent-page", auth = "public")]
pub async fn consent_page(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
	Query(input): Query<ConsentQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(
			mcp_oauth::consent_page(outside, &service.runtime, request.headers, input).await,
		)
	}))
	.await
}

#[post("/oauth/consent", name = "mcp-consent", auth = "public")]
pub async fn consent(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
	Form(input): Form<Consent>,
) -> ViewResult<Response> {
	crate::http::response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				mcp_oauth::consent(outside, &service.runtime, request.headers, input).await
			},
		))
		.await,
	)
}

#[post("/oauth/token", name = "mcp-token", auth = "public")]
pub async fn token(
	#[inject] service: Depends<DashboardSessions>,
	Form(input): Form<TokenRequest>,
) -> ViewResult<Response> {
	match crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| mcp_oauth::token(outside, &service.runtime, input).await,
	))
	.await
	{
		Ok(tokens) => crate::http::json(Ok(tokens)).map(|response| {
			response
				.with_header("Cache-Control", "no-store")
				.with_header("Access-Control-Allow-Origin", "*")
		}),
		Err(error) => error.response(),
	}
}

#[post("/oauth/revoke", name = "mcp-revoke", auth = "public")]
pub async fn revoke(
	#[inject] service: Depends<DashboardSessions>,
	Form(input): Form<RevocationRequest>,
) -> ViewResult<Response> {
	crate::http::status(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				mcp_oauth::revoke_token(outside, &service.runtime, input)
					.await
					.map(|()| StatusCode::OK)
			},
		))
		.await,
	)
}

/// `/mcp` until the MCP entrance lands (#1208): it challenges clients without
/// a valid MCP token, naming where to sign in, and tells signed-in clients
/// that the entrance is not available yet.
async fn entrance(
	outside: &mut aidash_application::OutsideTx,
	service: &DashboardSessions,
	request: &Request,
) -> ViewResult<Response> {
	let f = &service.runtime;
	let Some(config) = f.config.dashboard_session() else {
		return crate::http::response(Err(crate::Error::NotFound(
			"dashboard sign-in is not configured".into(),
		)));
	};
	let challenge = format!(
		"Bearer resource_metadata=\"{}\"",
		mcp_oauth::resource_metadata(config.public_origin)
	);
	let signed_in = match mcp_oauth::access_token(&request.headers) {
		Some(token) => mcp_oauth::session_record(outside, f, token).await.is_ok(),
		None => false,
	};
	if !signed_in {
		return Ok(Response::new(StatusCode::UNAUTHORIZED)
			.with_header("WWW-Authenticate", &challenge)
			.with_header("Cache-Control", "no-store"));
	}
	let body = serde_json::json!({
		"jsonrpc": "2.0",
		"id": null,
		"error": {"code": -32601, "message": "the Aidash MCP entrance is not available yet (#1208)"},
	});
	Ok(Response::new(StatusCode::NOT_IMPLEMENTED)
		.with_header("Content-Type", "application/json")
		.with_header("Cache-Control", "no-store")
		.with_body(body.to_string().into_bytes()))
}

#[post("/mcp", name = "mcp-entrance", auth = "public")]
pub async fn entrance_post(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		entrance(outside, &service, &request).await
	}))
	.await
}

#[get("/mcp", name = "mcp-entrance-stream", auth = "public")]
pub async fn entrance_get(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		entrance(outside, &service, &request).await
	}))
	.await
}

#[get("/api/mcp-clients", name = "mcp-clients-list", auth = "public")]
pub async fn list_clients(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			mcp_oauth::list_clients(outside, &service.runtime, &request.headers).await,
		)
		.map(|response| response.with_header("Cache-Control", "no-store"))
	}))
	.await
}

#[delete("/api/mcp-clients/{id}", name = "mcp-clients-revoke", auth = "public")]
pub async fn revoke_client(
	#[inject] service: Depends<DashboardSessions>,
	request: Request,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::status(
			mcp_oauth::revoke_client(outside, &service.runtime, &request.headers, id)
				.await
				.map(|()| StatusCode::NO_CONTENT),
		)
	}))
	.await
}
