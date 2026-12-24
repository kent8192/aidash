//! REST HTTP endpoints for Tenant Apps and App Placements (#1658).
//!
//! Endpoint paths, verbs, query parameters, and JSON envelopes match
//! `web/src/tenant-apps/api.ts` and `web/src/tenant-apps/model.ts`.
use super::{
	builtins,
	duty_drafts::{self, CreateAppDutyRequest, DutyDraftRequest},
	listings::{self, PublishAppRequest, TakeInAppRequest},
	service::{
		self, CreatePlacementRequest, IssueTicketRequest, MarketplacePackageBundle,
		SelectServingVersionRequest, SetAlwaysOnRequest, TenantAppsError, TenantAppsResult,
		UpdatePlacementRequest, WithdrawVersionRequest,
	},
	trials::{self, OpenTrialRequest},
};
use crate::{
	Error, authorization::identity::Actor, database::provider_io, federation::Federation,
	http::json::Json,
};
use aidash_application::OutsideTx;
use reinhardt::{
	Path, Query, Request, Response, StatusCode, delete, get, http::ViewResult, patch, post,
};
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

const MAX_INSTALL_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct NodeQuery {
	#[serde(default)]
	pub node: Option<String>,
}

fn require_subject(
	actor: Actor,
) -> TenantAppsResult<crate::authorization::identity::SubjectIdentity> {
	match actor {
		Actor::Subject(identity) => Ok(identity),
		Actor::DeploymentAdministrator => Err(TenantAppsError::Server(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))),
	}
}

/// Gives a request the one capability its transactions and App Pod calls share.
async fn rooted<T>(
	work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> TenantAppsResult<T>,
) -> TenantAppsResult<T> {
	provider_io::run_owner(provider_io::run_root(work)).await
}

fn json_ok<T: serde::Serialize>(status: StatusCode, value: T) -> Response {
	Response::new(status)
		.with_header("Content-Type", "application/json")
		.with_body(serde_json::to_vec(&value).expect("tenant app JSON response serializes"))
}

fn respond<T: serde::Serialize>(
	status: StatusCode,
	result: TenantAppsResult<T>,
) -> ViewResult<Response> {
	Ok(match result {
		Ok(value) => json_ok(status, value),
		Err(err) => err.http_response(),
	})
}

fn respond_empty(result: TenantAppsResult<()>) -> ViewResult<Response> {
	Ok(match result {
		Ok(()) => Response::new(StatusCode::NO_CONTENT),
		Err(err) => err.http_response(),
	})
}

fn extract_boundary(content_type: &str) -> Option<String> {
	for param in content_type.split(';').skip(1) {
		let trimmed = param.trim();
		if let Some(value) = trimmed.strip_prefix("boundary=") {
			let unquoted = value
				.trim()
				.strip_prefix('"')
				.and_then(|s| s.strip_suffix('"'))
				.unwrap_or_else(|| value.trim());
			if !unquoted.is_empty() && !unquoted.contains(['\r', '\n']) {
				return Some(unquoted.to_owned());
			}
		}
	}
	None
}

fn extract_multipart_package(content_type: &str, body: &[u8]) -> TenantAppsResult<Vec<u8>> {
	let boundary = extract_boundary(content_type).ok_or_else(|| {
		TenantAppsError::invalid("INVALID_MULTIPART", "multipart boundary is missing")
	})?;
	let delimiter = format!("--{boundary}").into_bytes();
	let mut cursor = 0_usize;
	while let Some(rel_start) = body[cursor..]
		.windows(delimiter.len())
		.position(|window| window == delimiter.as_slice())
	{
		let part_start = cursor + rel_start + delimiter.len();
		if body[part_start..].starts_with(b"--") {
			break;
		}
		let header_start = if body[part_start..].starts_with(b"\r\n") {
			part_start + 2
		} else if body[part_start..].starts_with(b"\n") {
			part_start + 1
		} else {
			cursor = part_start;
			continue;
		};
		let next_rel = body[header_start..]
			.windows(delimiter.len())
			.position(|window| window == delimiter.as_slice())
			.ok_or_else(|| {
				TenantAppsError::invalid("INVALID_MULTIPART", "unterminated multipart body")
			})?;
		let part = &body[header_start..header_start + next_rel];
		cursor = header_start + next_rel;
		let (headers_bytes, payload_with_sep) =
			if let Some(idx) = part.windows(4).position(|window| window == b"\r\n\r\n") {
				(&part[..idx], &part[idx + 4..])
			} else if let Some(idx) = part.windows(2).position(|window| window == b"\n\n") {
				(&part[..idx], &part[idx + 2..])
			} else {
				continue;
			};
		let headers_text = String::from_utf8_lossy(headers_bytes);
		let is_package = headers_text.lines().any(|line| {
			let lower = line.to_ascii_lowercase();
			lower.starts_with("content-disposition:") && lower.contains("name=\"package\"")
		});
		if !is_package {
			continue;
		}
		let payload = payload_with_sep
			.strip_suffix(b"\r\n")
			.or_else(|| payload_with_sep.strip_suffix(b"\n"))
			.unwrap_or(payload_with_sep);
		return Ok(payload.to_vec());
	}
	Err(TenantAppsError::invalid(
		"MISSING_PACKAGE",
		"multipart form upload must include a 'package' file field",
	))
}

#[get("/api/tenant-apps", name = "tenant-app-list", auth = "protected")]
pub async fn list_tenant_apps(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Query(query): Query<NodeQuery>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::list_tenant_apps(outside, &runtime, &identity, loaded, query.node.as_deref()).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/tenant-apps/install",
	name = "tenant-app-install",
	auth = "protected"
)]
pub async fn install_marketplace(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	request: Request,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let body = request.body();
		if body.len() > MAX_INSTALL_BODY_BYTES {
			return Err(TenantAppsError::invalid(
				"PACKAGE_TOO_LARGE",
				"app package exceeds 64 MiB upload cap",
			));
		}
		let content_type = request
			.headers
			.get("content-type")
			.and_then(|value| value.to_str().ok())
			.unwrap_or("");
		let raw_bundle = if content_type
			.to_ascii_lowercase()
			.starts_with("multipart/form-data")
		{
			extract_multipart_package(content_type, body)?
		} else {
			body.to_vec()
		};
		let bundle: MarketplacePackageBundle =
			serde_json::from_slice(&raw_bundle).map_err(|err| {
				TenantAppsError::invalid(
					"INVALID_PACKAGE",
					format!("expected JSON Marketplace package bundle: {err}"),
				)
			})?;
		let loaded = builtins::shipped()?;
		let allowlist = builtins::default_cdn_allowlist();
		service::install_marketplace_package(
			outside, &runtime, &identity, loaded, &allowlist, bundle,
		)
		.await
	})
	.await;
	respond(StatusCode::CREATED, result)
}

#[get(
	"/api/tenant-apps/{app_id}",
	name = "tenant-app-get",
	auth = "protected"
)]
pub async fn get_tenant_app(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(app_id): Path<String>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::get_tenant_app(outside, &runtime, &identity, loaded, &app_id).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/tenant-apps/{app_id}/serving-version",
	name = "tenant-app-serving-version",
	auth = "protected"
)]
pub async fn select_serving_version(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(app_id): Path<String>,
	Json(input): Json<SelectServingVersionRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::select_serving_version(
			outside,
			&runtime,
			&identity,
			loaded,
			&app_id,
			&input.version,
		)
		.await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/tenant-apps/{app_id}/versions/{version}/trial",
	name = "tenant-app-version-trial",
	auth = "protected"
)]
pub async fn open_trial(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((app_id, version)): Path<(String, String)>,
	Json(input): Json<OpenTrialRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		trials::open(
			outside, &runtime, &identity, loaded, &app_id, &version, input,
		)
		.await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/tenant-apps/{app_id}/versions/{version}/withdraw",
	name = "tenant-app-version-withdraw",
	auth = "protected"
)]
pub async fn withdraw_version(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((app_id, version)): Path<(String, String)>,
	Json(input): Json<WithdrawVersionRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::withdraw_app_version(
			outside,
			&runtime,
			&identity,
			loaded,
			&app_id,
			&version,
			input.reason.as_deref(),
		)
		.await
	})
	.await;
	respond_empty(result)
}

#[post(
	"/api/tenant-apps/{app_id}/versions/{version}/publish",
	name = "tenant-app-version-publish",
	auth = "protected"
)]
pub async fn publish_version(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((app_id, version)): Path<(String, String)>,
	Json(input): Json<PublishAppRequest>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		Ok(listings::publish(outside, &runtime, &identity, &app_id, &version, input).await?)
	})
	.await;
	Ok(result.unwrap_or_else(TenantAppsError::http_response))
}

#[post(
	"/api/marketplace/packages/{key}/app",
	name = "marketplace-take-in-app",
	auth = "protected"
)]
pub async fn take_in_listing(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(key): Path<String>,
	Json(input): Json<TakeInAppRequest>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		listings::take_in(
			outside,
			&runtime,
			&identity,
			loaded,
			&key,
			Some(&input.digest),
			None,
		)
		.await
	})
	.await;
	respond(StatusCode::CREATED, result)
}

#[patch(
	"/api/tenant-apps/{app_id}/always-on",
	name = "tenant-app-always-on",
	auth = "protected"
)]
pub async fn set_always_on(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(app_id): Path<String>,
	Json(input): Json<SetAlwaysOnRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::set_app_always_on(
			outside,
			&runtime,
			&identity,
			loaded,
			&app_id,
			input.always_on,
		)
		.await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[get("/api/app-placements", name = "app-placement-list", auth = "protected")]
pub async fn list_placements(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Query(query): Query<NodeQuery>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::list_placements(outside, &runtime, &identity, loaded, query.node.as_deref()).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/app-placements",
	name = "app-placement-create",
	auth = "protected"
)]
pub async fn create_placement(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Json(input): Json<CreatePlacementRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::create_placement(outside, &runtime, &identity, loaded, input).await
	})
	.await;
	respond(StatusCode::CREATED, result)
}

#[post(
	"/api/app-placements/warm",
	name = "app-placement-warm",
	auth = "protected"
)]
pub async fn warm_placements(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Query(query): Query<NodeQuery>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::warm_recent_placements(outside, &runtime, &identity, loaded, query.node.as_deref())
			.await
			.map(|_| ())
	})
	.await;
	respond_empty(result)
}

#[get(
	"/api/app-placements/{id}",
	name = "app-placement-get",
	auth = "protected"
)]
pub async fn get_placement(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::get_placement(outside, &runtime, &identity, loaded, id).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[patch(
	"/api/app-placements/{id}",
	name = "app-placement-update",
	auth = "protected"
)]
pub async fn update_placement(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<UpdatePlacementRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::update_placement(outside, &runtime, &identity, loaded, id, input).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[delete(
	"/api/app-placements/{id}",
	name = "app-placement-delete",
	auth = "protected"
)]
pub async fn delete_placement(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		service::delete_placement(outside, &runtime, &identity, id).await
	})
	.await;
	respond_empty(result)
}

#[get(
	"/api/app-placements/{id}/audit",
	name = "app-placement-audit",
	auth = "protected"
)]
pub async fn list_placement_audit(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let loaded = builtins::shipped()?;
		let identity = require_subject(actor)?;
		service::list_placement_audit(outside, &runtime, &identity, loaded, id).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/app-placements/{id}/ticket",
	name = "app-placement-ticket",
	auth = "protected"
)]
pub async fn issue_ticket(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
	Json(input): Json<IssueTicketRequest>,
) -> ViewResult<Response> {
	let origin = request
		.headers
		.get("origin")
		.and_then(|value| value.to_str().ok())
		.map(str::to_owned)
		.unwrap_or_else(|| runtime.config.dashboard_origin.clone());
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::issue_placement_ticket(
			outside,
			&runtime,
			&identity,
			loaded,
			id,
			&input.path,
			&origin,
		)
		.await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/app-placements/{id}/pin",
	name = "app-placement-pin",
	auth = "protected"
)]
pub async fn pin_placement(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::set_placement_pin(outside, &runtime, &identity, loaded, id, true).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[delete(
	"/api/app-placements/{id}/pin",
	name = "app-placement-unpin",
	auth = "protected"
)]
pub async fn unpin_placement(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		service::set_placement_pin(outside, &runtime, &identity, loaded, id, false).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/app-placements/{id}/duty-drafts",
	name = "app-placement-duty-draft",
	auth = "protected"
)]
pub async fn draft_duty(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<DutyDraftRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		duty_drafts::draft(outside, &runtime, &identity, loaded, id, input).await
	})
	.await;
	respond(StatusCode::OK, result)
}

#[post(
	"/api/app-placements/{id}/duties",
	name = "app-placement-duty-create",
	auth = "protected"
)]
pub async fn create_duty(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<CreateAppDutyRequest>,
) -> ViewResult<Response> {
	let result = rooted(async |outside| {
		let identity = require_subject(actor)?;
		let loaded = builtins::shipped()?;
		duty_drafts::create(outside, &runtime, &identity, loaded, id, input).await
	})
	.await;
	respond(StatusCode::CREATED, result)
}
