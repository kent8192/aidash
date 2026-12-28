//! Authorized service layer and Viewer Token codec for Tenant Apps (#1658).
use super::{
	builtins::{self, BuiltinAppPackage},
	listings::{self, UpstreamUpdateDto},
	pod_runtime::{self, WarmApp},
	reach::{AppApprovals, Reach, Viewer},
	repository::{
		self, ServingVersionRecord, StoredAppVersion, StoredPlacement, StoredPlacementChange,
	},
	trials,
};
use crate::{
	Error, Result,
	apps::{
		marketplace::services::storage,
		registry::services::management::{record_script_version, test_script_version},
	},
	authorization::{access::Access, identity::SubjectIdentity},
	federation::Federation,
};
use aidash_application::{
	OutsideTx,
	apps::{
		PlacementAuditAction, ValidatedPackage, bundled_tool_entries, format_settings_errors,
		validate_package_bundle,
	},
	preview::ticket_url,
};
use aidash_domain::{
	app_api::{
		AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects, flows::DeclaredFlow,
	},
	apps::{
		AppDutyTemplate, AppManifest, AppSource, BundledToolRuntime, ListingOrigin,
		PlacementScopeKind, PlacementSpec, ServingVersionDecision, SettingsValidationError,
		ViewerAccess, decide_serving_switch, decide_serving_withdrawal, is_safe_relative_path,
		narrow_allowed_nodes, narrow_viewer_access, validate_placement_settings,
	},
	identity::tenant_administration::{
		CATALOG_APPROVE, COLLECTION, MARKETPLACE_INSTALL, NODE_ADMINISTER, NODE_READ,
		POLICY_UPDATE, REGISTRY_CREATE,
	},
	nodes::NodeName,
	preview::{
		PreviewLabel, PreviewSecret, TICKET_SECONDS, landing_path_is_safe,
		origin as canonical_origin,
	},
	registry::EntityRef,
	tool::script::ScriptToolConfig,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Duration, Utc};
use reinhardt::{Response, StatusCode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Lifetime of every request-scoped Viewer Token (#1658 d8, d37).
pub const VIEWER_TOKEN_SECONDS: i64 = 60;
/// Lookback window for App Pod pre-warming on app list open (#1658 d17).
pub const RECENT_WARM_DAYS: i64 = 7;

/// Structured error envelope matching `web/src/tenant-apps/model.ts`.
#[derive(Debug, thiserror::Error)]
pub enum TenantAppsError {
	#[error("placement settings failed schema validation")]
	SettingsValidation(Vec<SettingsValidationError>),
	#[error("{message}")]
	Code {
		status: StatusCode,
		code: &'static str,
		message: String,
	},
	#[error(transparent)]
	Server(#[from] Error),
}

impl TenantAppsError {
	pub fn withdrawn(message: impl Into<String>) -> Self {
		Self::Code {
			status: StatusCode::GONE,
			code: "APP_WITHDRAWN",
			message: message.into(),
		}
	}

	pub fn cookie_required(message: impl Into<String>) -> Self {
		Self::Code {
			status: StatusCode::FORBIDDEN,
			code: "COOKIE_REQUIRED",
			message: message.into(),
		}
	}

	pub fn preview_unavailable(message: impl Into<String>) -> Self {
		Self::Code {
			status: StatusCode::SERVICE_UNAVAILABLE,
			code: "PREVIEW_UNAVAILABLE",
			message: message.into(),
		}
	}

	pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
		Self::Code {
			status: StatusCode::CONFLICT,
			code,
			message: message.into(),
		}
	}

	pub fn invalid(code: &'static str, message: impl Into<String>) -> Self {
		Self::Code {
			status: StatusCode::BAD_REQUEST,
			code,
			message: message.into(),
		}
	}

	pub fn http_response(self) -> Response {
		match self {
			Self::SettingsValidation(errors) => {
				let summary = format_settings_errors(&errors);
				let body = json!({
					"code": "INVALID_SETTINGS",
					"message": summary,
					"errors": errors,
				});
				Response::new(StatusCode::BAD_REQUEST)
					.with_header("Content-Type", "application/json")
					.with_body(
						serde_json::to_vec(&body).expect("settings error envelope serializes"),
					)
			}
			Self::Code {
				status,
				code,
				message,
			} => {
				let body = json!({
					"code": code,
					"message": message,
				});
				Response::new(status)
					.with_header("Content-Type", "application/json")
					.with_body(
						serde_json::to_vec(&body).expect("tenant app error envelope serializes"),
					)
			}
			Self::Server(err) => err.http_response(),
		}
	}
}

pub type TenantAppsResult<T> = std::result::Result<T, TenantAppsError>;

/// DTO matching `BundledScriptTool` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BundledScriptToolDto {
	pub name: String,
	pub runtime: String,
	pub description: BTreeMap<String, String>,
	pub declared_effects: Vec<String>,
	/// What the tool may send past its Node once each flow is approved.
	pub data_flows: Vec<DeclaredFlow>,
}

/// DTO matching `AppVersion` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AppVersionDto {
	pub id: Uuid,
	pub version: String,
	pub source: AppSource,
	pub name: BTreeMap<String, String>,
	pub description: BTreeMap<String, String>,
	pub declared_effects: Vec<String>,
	pub bundled_tools: Vec<BundledScriptToolDto>,
	pub settings_schema: Option<Value>,
	pub approved: bool,
	pub approved_at: Option<DateTime<Utc>>,
	pub withdrawn: bool,
	pub withdrawn_at: Option<DateTime<Utc>>,
	pub created_at: DateTime<Utc>,
	pub cdn_urls: Vec<String>,
	/// The Marketplace Listing the version was taken from.
	pub listing: Option<ListingOrigin>,
	/// `<app id>@<version>` of the app it was customized from.
	pub customized_from: Option<String>,
}

/// DTO matching `ServingVersion` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServingVersionDto {
	pub app_id: String,
	pub version: String,
	pub selected_by: Option<String>,
	pub selected_at: Option<DateTime<Utc>>,
	pub previous_version: Option<String>,
	pub pod_status: String,
	pub always_on: bool,
}

/// DTO matching `ViewerRestriction` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ViewerRestrictionDto {
	#[serde(default)]
	pub subjects: Vec<String>,
	#[serde(default)]
	pub groups: Vec<String>,
}

impl ViewerRestrictionDto {
	pub fn into_viewer_access(self) -> ViewerAccess {
		ViewerAccess::Restricted {
			subjects: self.subjects.into_iter().collect(),
			groups: self.groups.into_iter().collect(),
		}
	}

	pub fn from_viewer_access(access: &ViewerAccess) -> Option<Self> {
		match access {
			ViewerAccess::AllMembers => None,
			ViewerAccess::Restricted { subjects, groups } => Some(Self {
				subjects: subjects.iter().cloned().collect(),
				groups: groups.iter().cloned().collect(),
			}),
		}
	}
}

/// DTO matching `AppPlacement` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AppPlacementDto {
	pub id: Uuid,
	pub app_id: String,
	pub app_name: BTreeMap<String, String>,
	pub source: AppSource,
	pub scope: PlacementScopeKind,
	pub node: Option<String>,
	pub allowed_nodes: Vec<String>,
	pub name: String,
	pub origin: String,
	pub settings: Value,
	pub viewer_restriction: Option<ViewerRestrictionDto>,
	pub pinned: bool,
	pub serving_version: Option<String>,
	pub pod_status: String,
	pub last_opened_at: Option<DateTime<Utc>>,
	pub updated_at: DateTime<Utc>,
	pub updated_by: Option<String>,
	pub revision: i64,
}

/// DTO matching `PlacementAuditEntry` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlacementAuditEntryDto {
	pub id: Uuid,
	pub placement_id: Uuid,
	pub actor: String,
	pub changed_at: DateTime<Utc>,
	pub summary: String,
	pub settings_changed: bool,
	pub restriction_changed: bool,
}

/// DTO matching `TenantAppSummary` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TenantAppSummaryDto {
	pub id: String,
	pub source: AppSource,
	pub name: BTreeMap<String, String>,
	pub description: BTreeMap<String, String>,
	pub versions: Vec<AppVersionDto>,
	pub serving: Option<ServingVersionDto>,
	pub placements: Vec<AppPlacementDto>,
	/// A newer version of the app this one was customized from. Only a Tenant
	/// Administrator is told.
	pub upstream_update: Option<UpstreamUpdateDto>,
}

/// DTO matching `AppTicketResponse` in `web/src/tenant-apps/model.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppTicketResponseDto {
	pub url: String,
	pub origin: String,
	pub expires_at: DateTime<Utc>,
	pub pod_status: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePlacementRequest {
	pub app_id: String,
	pub scope: PlacementScopeKind,
	#[serde(default)]
	pub node: Option<String>,
	#[serde(default)]
	pub allowed_nodes: Vec<String>,
	pub name: String,
	pub settings: Value,
	#[serde(default)]
	pub viewer_restriction: Option<ViewerRestrictionDto>,
}

fn deserialize_double_option<'de, D, T>(
	deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
	D: serde::Deserializer<'de>,
	T: Deserialize<'de>,
{
	Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatePlacementRequest {
	#[serde(default)]
	pub name: Option<String>,
	#[serde(default)]
	pub allowed_nodes: Option<Vec<String>>,
	#[serde(default)]
	pub settings: Option<Value>,
	#[serde(default, deserialize_with = "deserialize_double_option")]
	pub viewer_restriction: Option<Option<ViewerRestrictionDto>>,
	#[serde(default)]
	pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectServingVersionRequest {
	pub version: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WithdrawVersionRequest {
	#[serde(default)]
	pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetAlwaysOnRequest {
	pub always_on: bool,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IssueTicketRequest {
	#[serde(default = "default_ticket_path")]
	pub path: String,
}

fn default_ticket_path() -> String {
	"/".to_owned()
}

/// JSON package envelope accepted by `POST /api/tenant-apps/install`.
///
/// File values may be plain UTF-8 text or prefixed with `base64:` for binary assets.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarketplacePackageBundle {
	pub manifest: AppManifest,
	pub files: BTreeMap<String, String>,
	#[serde(default)]
	pub customized_from: Option<String>,
}

/// Derives the HMAC-SHA256 Viewer Token signing key via `collections::scope_token`
/// so Viewer Tokens, Script tokens, and `boundary.rs` share one key and format.
pub fn derive_viewer_token_key(seed_key: &[u8; 32]) -> Result<[u8; 32]> {
	crate::apps::collections::scope_token::signing_key_from_seed(seed_key)
}

/// Strips mutating and side-effecting effects when minting a read-only GET/HEAD
/// Viewer Token (#1658 d10).
pub fn narrow_effects_for_method(effects: &DeclaredEffects, read_only: bool) -> DeclaredEffects {
	if !read_only {
		return effects.clone();
	}
	DeclaredEffects::new(
		effects
			.iter()
			.filter(|effect| {
				matches!(
					effect,
					DeclaredEffect::RecordsRead | DeclaredEffect::Aidash(_)
				)
			})
			.cloned(),
	)
}

/// Mints a signed, 60-second Placement-scoped Viewer Token using the unified
/// `aidash_app_` format recognized by `POST /api/app`.
pub fn mint_viewer_token(signing_key: &[u8; 32], claims: &AppTokenClaims) -> Result<String> {
	crate::apps::collections::scope_token::mint_with_key(signing_key, claims)
}

/// Verifies a signed `aidash_app_` Viewer Token and checks its expiration against `now_ts`.
pub fn verify_viewer_token(
	signing_key: &[u8; 32],
	token: &str,
	now_ts: i64,
) -> Result<AppTokenClaims> {
	let claims =
		crate::apps::collections::scope_token::verify_claims_at(signing_key, token, now_ts)?;
	if claims.caller_kind != AppCallerKind::ViewerToken {
		return Err(Error::Unauthorized);
	}
	Ok(claims)
}

fn localized(text: &str) -> BTreeMap<String, String> {
	let mut map = BTreeMap::new();
	map.insert("en".to_owned(), text.to_owned());
	map
}

fn bundled_tool_dtos(manifest: &AppManifest) -> Vec<BundledScriptToolDto> {
	manifest
		.bundled_tools
		.iter()
		.map(|tool| BundledScriptToolDto {
			name: tool.name.clone(),
			runtime: match tool.runtime {
				BundledToolRuntime::Python => "python".to_owned(),
				BundledToolRuntime::Deno => "typescript".to_owned(),
			},
			description: localized(&tool.description),
			declared_effects: tool.declared_effects.clone(),
			data_flows: tool.data_flows.clone(),
		})
		.collect()
}

fn builtin_version_dto(pkg: &BuiltinAppPackage) -> AppVersionDto {
	AppVersionDto {
		id: pkg.version_id,
		version: pkg.manifest.version.clone(),
		source: AppSource::Builtin,
		name: localized(&pkg.manifest.name),
		description: localized(&pkg.manifest.description),
		declared_effects: pkg.manifest.declared_effects.clone(),
		bundled_tools: bundled_tool_dtos(&pkg.manifest),
		settings_schema: Some(pkg.manifest.settings_schema.clone()),
		approved: true,
		approved_at: None,
		withdrawn: false,
		withdrawn_at: None,
		created_at: Utc::now(),
		cdn_urls: pkg
			.manifest
			.cdn_dependencies
			.iter()
			.map(|dep| dep.url.clone())
			.collect(),
		listing: None,
		customized_from: None,
	}
}

fn stored_version_dto(stored: &StoredAppVersion) -> AppVersionDto {
	AppVersionDto {
		id: stored.version_id,
		version: stored.manifest.version.clone(),
		source: stored.source,
		name: localized(&stored.manifest.name),
		description: localized(&stored.manifest.description),
		declared_effects: stored.manifest.declared_effects.clone(),
		bundled_tools: bundled_tool_dtos(&stored.manifest),
		settings_schema: Some(stored.manifest.settings_schema.clone()),
		approved: stored.approved,
		approved_at: stored.approved_at,
		withdrawn: stored.withdrawn,
		withdrawn_at: stored.withdrawn_at,
		created_at: stored.created_at,
		cdn_urls: stored
			.manifest
			.cdn_dependencies
			.iter()
			.map(|dep| dep.url.clone())
			.collect(),
		listing: stored.listing.clone(),
		customized_from: stored.customized_from.clone(),
	}
}

pub(crate) fn subject_groups_of(access: &Access, subject: &str) -> BTreeSet<String> {
	access
		.snapshot
		.bundle
		.subjects
		.get(subject)
		.map(|entry| entry.groups.clone())
		.unwrap_or_default()
}

pub(crate) async fn readable_local_nodes(access: &mut Access) -> Result<Vec<NodeName>> {
	let tenant = access.identity.tenant.clone();
	let nodes = crate::apps::identity::repositories::nodes::list_live(
		&mut **access.tx.native_mut(),
		&tenant,
	)
	.await?;
	let mut readable = Vec::new();
	for node in nodes {
		let resource = access.resource(
			"node",
			node.name.as_str(),
			crate::apps::identity::repositories::nodes::policy_attributes(
				&node.label,
				node.default,
			),
		);
		if access.decide(&resource, NODE_READ).await? {
			readable.push(node.name);
		}
	}
	Ok(readable)
}

pub(crate) async fn require_tenant_admin(access: &mut Access) -> Result<()> {
	let resource = access.resource("policy", COLLECTION, json!({}));
	access.require(&resource, POLICY_UPDATE).await
}

/// Whether the caller is a Tenant Administrator, as a hint for what to show.
pub(crate) async fn administers(access: &mut Access) -> Result<bool> {
	let resource = access.resource("policy", COLLECTION, json!({}));
	access.decide_hint(&resource, POLICY_UPDATE).await
}

pub(crate) async fn require_manage_placement(
	access: &mut Access,
	scope: PlacementScopeKind,
	node: Option<&NodeName>,
) -> Result<()> {
	match scope {
		PlacementScopeKind::Node => {
			let node_name =
				node.ok_or_else(|| Error::Invalid("node placement requires a node name".into()))?;
			let resource = access.node_resource(node_name).await?;
			access.require(&resource, NODE_ADMINISTER).await
		}
		PlacementScopeKind::Tenant => require_tenant_admin(access).await,
	}
}

/// Whether this person passes [`require_manage_placement`].
pub(crate) async fn manages_placement(
	access: &mut Access,
	scope: PlacementScopeKind,
	node: Option<&NodeName>,
) -> Result<bool> {
	match require_manage_placement(access, scope, node).await {
		Ok(()) => Ok(true),
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

pub(super) async fn require_catalog_approver(
	access: &mut Access,
	app_id: &str,
	version: &str,
	source: AppSource,
) -> Result<()> {
	let source_label = match source {
		AppSource::Builtin => "builtin",
		AppSource::Marketplace => "marketplace",
	};
	let resource = access.resource(
		"registry",
		format!("app/{app_id}@{version}"),
		json!({ "kind": "app", "id": app_id, "version": version, "source": source_label }),
	);
	access.require(&resource, CATALOG_APPROVE).await
}

pub(super) async fn require_marketplace_install(access: &mut Access) -> Result<()> {
	let resource = access.resource(
		"registry",
		format!("app/{COLLECTION}"),
		json!({ "kind": "app" }),
	);
	access.require(&resource, MARKETPLACE_INSTALL).await?;
	access.require(&resource, REGISTRY_CREATE).await
}

/// `reach` holds the Nodes where this person may use the app at all.
pub(crate) fn can_view_placement_in_node(
	placement: &StoredPlacement,
	viewer: &str,
	viewer_groups: &BTreeSet<String>,
	reach: &Reach,
	filter_node: Option<&NodeName>,
) -> bool {
	if !placement.spec.viewer_access.allows(viewer, viewer_groups) {
		return false;
	}
	match placement.spec.scope {
		PlacementScopeKind::Node => {
			let Some(node) = &placement.spec.node else {
				return false;
			};
			if !reach.contains(node) {
				return false;
			}
			filter_node.is_none_or(|target| target == node)
		}
		PlacementScopeKind::Tenant => {
			let matches_filter = match filter_node {
				None => true,
				Some(target) => {
					reach.contains(target)
						&& placement
							.spec
							.allowed_nodes
							.as_ref()
							.is_none_or(|set| set.contains(target))
				}
			};
			if !matches_filter {
				return false;
			}
			match &placement.spec.allowed_nodes {
				None => !reach.is_empty(),
				Some(set) => set.iter().any(|node| reach.contains(node)),
			}
		}
	}
}

pub(crate) fn preview_origin_for(f: &Federation, label: Option<&PreviewLabel>) -> String {
	let (Some(preview), Some(label)) = (&f.config.preview, label) else {
		return String::new();
	};
	let port = preview
		.public_port
		.map(|port| format!(":{port}"))
		.unwrap_or_default();
	format!("https://{}{port}", label.host(&preview.domain))
}

fn serving_dto_for_app(
	tenant: &str,
	app_id: &str,
	builtin: Option<&BuiltinAppPackage>,
	record: Option<&ServingVersionRecord>,
) -> Option<ServingVersionDto> {
	if let Some(pkg) = builtin {
		return Some(ServingVersionDto {
			app_id: app_id.to_owned(),
			version: pkg.manifest.version.clone(),
			selected_by: None,
			selected_at: None,
			previous_version: None,
			pod_status: pod_runtime::status(tenant, app_id, &pkg.manifest.version).to_owned(),
			always_on: record.is_some_and(|r| r.always_on),
		});
	}
	let record = record?;
	let version = record.version.clone()?;
	Some(ServingVersionDto {
		app_id: app_id.to_owned(),
		pod_status: pod_runtime::status(tenant, app_id, &version).to_owned(),
		version,
		selected_by: record.selected_by.clone(),
		selected_at: record.selected_at,
		previous_version: record.previous_version.clone(),
		always_on: record.always_on,
	})
}

#[allow(clippy::too_many_arguments)]
pub(super) fn placement_dto(
	f: &Federation,
	placement: &StoredPlacement,
	app_name: &str,
	label: Option<&PreviewLabel>,
	pinned: bool,
	last_opened_at: Option<DateTime<Utc>>,
	serving: Option<&ServingVersionDto>,
	raw_serving_status: Option<&str>,
) -> AppPlacementDto {
	let pod_status = serving
		.map(|s| s.pod_status.clone())
		.or_else(|| raw_serving_status.map(str::to_owned))
		.unwrap_or_else(|| "stopped".to_owned());
	AppPlacementDto {
		id: placement.spec.id,
		app_id: placement.spec.app_id.clone(),
		app_name: localized(app_name),
		source: placement.source,
		scope: placement.spec.scope,
		node: placement.spec.node.as_ref().map(|n| n.as_str().to_owned()),
		allowed_nodes: placement
			.spec
			.allowed_nodes
			.as_ref()
			.map(|set| set.iter().map(|n| n.as_str().to_owned()).collect())
			.unwrap_or_default(),
		name: placement.spec.name.clone(),
		origin: preview_origin_for(f, label),
		settings: placement.spec.settings.clone(),
		viewer_restriction: ViewerRestrictionDto::from_viewer_access(&placement.spec.viewer_access),
		pinned,
		serving_version: serving.map(|s| s.version.clone()),
		pod_status,
		last_opened_at,
		updated_at: placement.updated_at,
		updated_by: Some(placement.updated_by.clone()),
		revision: placement.revision,
	}
}

pub(crate) struct ResolvedAppEnvelope {
	pub source: AppSource,
	pub name: String,
	pub settings_schema: Value,
	pub viewer_access: ViewerAccess,
	pub allowed_nodes: Option<BTreeSet<NodeName>>,
	pub approved: bool,
	pub withdrawn: bool,
	/// Bounds every Placement of the app.
	pub approvals: AppApprovals,
}

pub(crate) async fn resolve_app_envelope(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	builtins: &[BuiltinAppPackage],
	app_id: &str,
) -> Result<ResolvedAppEnvelope> {
	if let Some(pkg) = builtins::find_builtin(builtins, app_id) {
		return Ok(ResolvedAppEnvelope {
			source: AppSource::Builtin,
			name: pkg.manifest.name.clone(),
			settings_schema: pkg.manifest.settings_schema.clone(),
			viewer_access: ViewerAccess::AllMembers,
			allowed_nodes: None,
			approved: true,
			withdrawn: false,
			approvals: AppApprovals::BUILT_IN,
		});
	}
	let serving = repository::get_serving_version(tx, tenant, app_id).await?;
	let versions = repository::list_app_versions(tx, tenant, app_id).await?;
	if versions.is_empty() {
		return Err(Error::NotFound(format!("tenant app '{app_id}' not found")));
	}
	let selected = serving
		.as_ref()
		.and_then(|s| s.version_id)
		.and_then(|id| versions.iter().find(|v| v.version_id == id))
		.or_else(|| versions.iter().rev().find(|v| v.approved && !v.withdrawn))
		.or_else(|| versions.last())
		.ok_or_else(|| Error::NotFound(format!("tenant app '{app_id}' not found")))?;
	Ok(ResolvedAppEnvelope {
		source: selected.source,
		name: selected.manifest.name.clone(),
		settings_schema: selected.manifest.settings_schema.clone(),
		viewer_access: selected.viewer_access.clone(),
		allowed_nodes: selected.allowed_nodes.clone(),
		approved: selected.approved,
		withdrawn: selected.withdrawn,
		approvals: AppApprovals::of(tx, tenant, selected).await?,
	})
}

/// Runs `work` in one authority transaction and keeps the answer the screen
/// understands: a refusal rolls back and still reaches the caller unchanged.
pub(super) async fn scoped<T>(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> TenantAppsResult<T>,
) -> TenantAppsResult<T> {
	locked(outside, f, identity, false, work).await
}

/// [`scoped`] for work that may take from an app what it reaches: it waits for
/// the requests of apps that [`reach::confirm`] let through, and the later ones
/// see its outcome. They hold the same policy lock shared until they commit.
///
/// [`reach::confirm`]: super::reach::confirm
async fn scoped_narrowing<T>(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> TenantAppsResult<T>,
) -> TenantAppsResult<T> {
	locked(outside, f, identity, true, work).await
}

async fn locked<T>(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	exclusive: bool,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> TenantAppsResult<T>,
) -> TenantAppsResult<T> {
	let mut refusal = None;
	let done =
		Access::scoped_exclusive_mode(outside, &f.store, identity, exclusive, async |access| {
			match work(access).await {
				Ok(value) => Ok(value),
				Err(TenantAppsError::Server(error)) => Err(error),
				Err(other) => {
					let rolled_back = Error::Invalid(other.to_string());
					refusal = Some(other);
					Err(rolled_back)
				}
			}
		})
		.await;
	match refusal {
		Some(refusal) => Err(refusal),
		None => done.map_err(TenantAppsError::Server),
	}
}

fn parse_allowed_nodes_opt(raw: &[String]) -> Result<Option<BTreeSet<NodeName>>> {
	if raw.is_empty() {
		return Ok(None);
	}
	let mut out = BTreeSet::new();
	for item in raw {
		out.insert(NodeName::parse(item)?);
	}
	Ok(Some(out))
}

pub(super) fn summarize_change(
	action: PlacementAuditAction,
	settings_changed: bool,
	restriction_changed: bool,
	name_changed: bool,
) -> String {
	match action {
		PlacementAuditAction::Created => "Created placement".to_owned(),
		PlacementAuditAction::Removed => "Removed placement".to_owned(),
		PlacementAuditAction::Updated => {
			let mut parts = Vec::new();
			if name_changed {
				parts.push("name");
			}
			if settings_changed {
				parts.push("settings");
			}
			if restriction_changed {
				parts.push("access restrictions");
			}
			if parts.is_empty() {
				"Updated placement".to_owned()
			} else {
				format!("Updated {}", parts.join(", "))
			}
		}
	}
}

pub async fn list_tenant_apps(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	node: Option<&str>,
) -> TenantAppsResult<Vec<TenantAppSummaryDto>> {
	let filter_node = node.map(NodeName::parse).transpose().map_err(Error::from)?;
	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let mut viewer = Viewer::of(access).await?;
		let serving_rows = repository::list_serving_versions(&mut **access.tx, &tenant).await?;
		let serving_map: BTreeMap<String, ServingVersionRecord> = serving_rows
			.into_iter()
			.map(|row| (row.app_id.clone(), row))
			.collect();
		let marketplace_versions =
			repository::list_all_app_versions(access.tx.native_mut(), &tenant).await?;
		let placements = repository::list_placements_for_tenant(&mut **access.tx, &tenant).await?;
		let labels = repository::list_app_preview_labels(access.tx.native_mut(), &tenant).await?;
		let pinned =
			repository::list_pinned_ids(&mut **access.tx, &tenant, &viewer.subject).await?;
		let last_opened =
			repository::list_last_opened_map(&mut **access.tx, &tenant, &viewer.subject).await?;

		let mut upstream_updates =
			listings::upstream_updates(f, access, builtins, &marketplace_versions).await?;

		let mut app_ids = BTreeSet::new();
		for pkg in builtins {
			app_ids.insert(pkg.manifest.id.clone());
		}
		for v in &marketplace_versions {
			app_ids.insert(v.manifest.id.clone());
		}

		let mut summaries = Vec::with_capacity(app_ids.len());
		for app_id in app_ids {
			let builtin = builtins::find_builtin(builtins, &app_id);
			let m_versions: Vec<&StoredAppVersion> = marketplace_versions
				.iter()
				.filter(|v| v.manifest.id == app_id)
				.collect();
			let source = if builtin.is_some() {
				AppSource::Builtin
			} else {
				AppSource::Marketplace
			};
			let (name, description) = if let Some(pkg) = builtin {
				(pkg.manifest.name.clone(), pkg.manifest.description.clone())
			} else if let Some(latest) = m_versions.last() {
				(
					latest.manifest.name.clone(),
					latest.manifest.description.clone(),
				)
			} else {
				(app_id.clone(), String::new())
			};
			let mut version_dtos = Vec::new();
			if let Some(pkg) = builtin {
				version_dtos.push(builtin_version_dto(pkg));
			}
			for v in m_versions {
				version_dtos.push(stored_version_dto(v));
			}
			let serving_row = serving_map.get(&app_id);
			let serving = serving_dto_for_app(&tenant, &app_id, builtin, serving_row);
			let mut app_placements = Vec::new();
			for p in placements.iter().filter(|p| p.spec.app_id == app_id) {
				if viewer
					.sees(access, builtins, p, filter_node.as_ref())
					.await?
				{
					app_placements.push(placement_dto(
						f,
						p,
						&name,
						labels.get(&p.spec.id),
						pinned.contains(&p.spec.id),
						last_opened.get(&p.spec.id).copied(),
						serving.as_ref(),
						serving_row.map(|r| r.pod_status.as_str()),
					));
				}
			}
			summaries.push(TenantAppSummaryDto {
				upstream_update: upstream_updates.remove(&app_id),
				id: app_id,
				source,
				name: localized(&name),
				description: localized(&description),
				versions: version_dtos,
				serving,
				placements: app_placements,
			});
		}
		Ok(summaries)
	})
	.await
}

pub async fn get_tenant_app(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	app_id: &str,
) -> TenantAppsResult<TenantAppSummaryDto> {
	let apps = list_tenant_apps(outside, f, identity, builtins, None).await?;
	apps.into_iter()
		.find(|app| app.id == app_id)
		.ok_or_else(|| {
			TenantAppsError::Server(Error::NotFound(format!("tenant app '{app_id}' not found")))
		})
}

pub async fn select_serving_version(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	app_id: &str,
	version_str: &str,
) -> TenantAppsResult<ServingVersionDto> {
	if builtins::find_builtin(builtins, app_id).is_some() {
		return Err(TenantAppsError::invalid(
			"BUILTIN_VERSION_FIXED",
			"built-in app serving version follows the Deployment release",
		));
	}
	let dto = scoped(outside, f, identity, async |access| {
		let tenant = identity.tenant.clone();
		let actor = access.identity.subject.clone();
		let now = Utc::now();
		repository::lock_app(&mut **access.tx, &tenant, app_id).await?;
		let target =
			repository::get_app_version(access.tx.native_mut(), &tenant, app_id, version_str)
				.await?
				.ok_or_else(|| {
					Error::NotFound(format!("app version '{app_id}@{version_str}' not found"))
				})?;
		require_catalog_approver(access, app_id, version_str, target.source).await?;
		let decision = decide_serving_switch(
			target.version_id,
			&target.manifest.version,
			target.approved,
			target.withdrawn,
		)
		.map_err(Error::from)?;
		let ServingVersionDecision::Serve {
			version_id,
			version,
			..
		} = decision
		else {
			return Err(TenantAppsError::Server(Error::Invalid(
				"unexpected serving decision".into(),
			)));
		};
		let existing = repository::get_serving_version(&mut **access.tx, &tenant, app_id).await?;
		let previous_version = existing
			.as_ref()
			.and_then(|row| row.last_run_before(&version));
		let always_on = existing.as_ref().is_some_and(|e| e.always_on);
		let next = ServingVersionRecord {
			tenant: tenant.clone(),
			app_id: app_id.to_owned(),
			source: target.source,
			version_id: Some(version_id),
			version: Some(version.clone()),
			previous_version: previous_version.clone(),
			selected_by: Some(actor.clone()),
			selected_at: Some(now),
			withdrawn_reason: None,
			withdrawn_at: None,
			always_on,
			pod_status: repository::STARTING.to_owned(),
			updated_at: now,
		};
		repository::upsert_serving_version(&mut **access.tx, &next).await?;
		trials::end(&mut **access.tx, &tenant, app_id, &version).await?;
		Ok(ServingVersionDto {
			app_id: app_id.to_owned(),
			version,
			selected_by: Some(actor),
			selected_at: Some(now),
			previous_version,
			pod_status: repository::STARTING.to_owned(),
			always_on,
		})
	})
	.await?;
	pod_runtime::warm(
		&identity.tenant,
		[WarmApp {
			app: app_id.to_owned(),
			version: dto.version.clone(),
		}],
	);
	Ok(dto)
}

/// Withdraws `target` with its bundled tools, and takes it out of service. The
/// caller read it under [`repository::lock_app`].
pub(super) async fn withdraw_in(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	mut target: StoredAppVersion,
	reason: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let EntityRef { id, version } = target.manifest.reference();
	target.withdrawn = true;
	target.withdrawn_at = Some(now);
	target.withdrawn_reason = Some(reason.to_owned());
	repository::update_app_version(&mut *tx, tenant, &target).await?;
	repository::delete_bundled_script_tools(&mut *tx, tenant, &id, &version).await?;
	let existing = repository::get_serving_version(&mut *tx, tenant, &id).await?;
	let decision = decide_serving_withdrawal(
		existing.as_ref().and_then(|e| e.version_id),
		target.version_id,
		reason,
	);
	if let Some(ServingVersionDecision::Unavailable { .. }) = decision {
		let next = ServingVersionRecord {
			tenant: tenant.to_owned(),
			app_id: id,
			source: target.source,
			version_id: None,
			version: None,
			previous_version: existing.as_ref().and_then(|e| e.version.clone()),
			selected_by: None,
			selected_at: None,
			withdrawn_reason: Some(reason.to_owned()),
			withdrawn_at: Some(now),
			always_on: existing.as_ref().is_some_and(|e| e.always_on),
			pod_status: "withdrawn".to_owned(),
			updated_at: now,
		};
		repository::upsert_serving_version(&mut *tx, &next).await?;
	}
	Ok(())
}

pub async fn withdraw_app_version(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	app_id: &str,
	version_str: &str,
	reason: Option<&str>,
) -> TenantAppsResult<()> {
	if builtins::find_builtin(builtins, app_id).is_some() {
		return Err(TenantAppsError::invalid(
			"BUILTIN_CANNOT_WITHDRAW",
			"built-in apps cannot be withdrawn; hide or restrict their Placements instead",
		));
	}
	let reason = reason
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.unwrap_or("Withdrawn by administrator")
		.to_owned();
	scoped_narrowing(outside, f, identity, async |access| {
		let tenant = identity.tenant.clone();
		let now = Utc::now();
		repository::lock_app(&mut **access.tx, &tenant, app_id).await?;
		let target =
			repository::get_app_version(access.tx.native_mut(), &tenant, app_id, version_str)
				.await?
				.ok_or_else(|| {
					Error::NotFound(format!("app version '{app_id}@{version_str}' not found"))
				})?;
		require_catalog_approver(access, app_id, version_str, target.source).await?;
		withdraw_in(access.tx.native_mut(), &tenant, target, &reason, now).await?;
		Ok(())
	})
	.await?;
	// A version that no longer serves may still finish requests in its Pod.
	pod_runtime::withdraw(outside, &f.store, &identity.tenant, app_id, version_str).await;
	Ok(())
}

pub async fn set_app_always_on(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	app_id: &str,
	always_on: bool,
) -> TenantAppsResult<ServingVersionDto> {
	let (dto, running_target) = scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let now = Utc::now();
		require_tenant_admin(access).await?;
		repository::lock_app(&mut **access.tx, &tenant, app_id).await?;
		let builtin = builtins::find_builtin(builtins, app_id);
		let existing = repository::get_serving_version(&mut **access.tx, &tenant, app_id).await?;
		let next = match (builtin, existing) {
			(Some(pkg), existing) => ServingVersionRecord {
				tenant: tenant.clone(),
				app_id: app_id.to_owned(),
				source: AppSource::Builtin,
				version_id: Some(pkg.version_id),
				version: Some(pkg.manifest.version.clone()),
				previous_version: existing.as_ref().and_then(|e| e.previous_version.clone()),
				selected_by: None,
				selected_at: None,
				withdrawn_reason: None,
				withdrawn_at: None,
				always_on,
				pod_status: existing
					.map(|e| e.pod_status)
					.unwrap_or_else(|| "stopped".to_owned()),
				updated_at: now,
			},
			(None, Some(mut row)) => {
				row.always_on = always_on;
				row.updated_at = now;
				row
			}
			(None, None) => {
				return Err(TenantAppsError::Server(Error::NotFound(format!(
					"tenant app '{app_id}' has no serving version"
				))));
			}
		};
		repository::upsert_serving_version(&mut **access.tx, &next).await?;
		let version = next.version.unwrap_or_default();
		let pod_status = pod_runtime::status(&tenant, app_id, &version).to_owned();
		let running_target = (pod_status == "running").then(|| (tenant.clone(), version.clone()));
		Ok((
			ServingVersionDto {
				app_id: app_id.to_owned(),
				pod_status,
				version,
				selected_by: next.selected_by,
				selected_at: next.selected_at,
				previous_version: next.previous_version,
				always_on: next.always_on,
			},
			running_target,
		))
	})
	.await?;
	if let Some((tenant, version)) = running_target
		&& let Ok(Some((package, current_always_on))) =
			pod_runtime::load(outside, &f.store, &tenant, app_id, &version).await
		&& let Err(error) =
			pod_runtime::ensure(outside, &f.store, &package, current_always_on).await
	{
		tracing::warn!(
			app = app_id,
			version,
			always_on,
			%error,
			"failed to propagate always_on priority to running app pod"
		);
	}
	Ok(dto)
}

/// Checks that the person may import `manifest`, that its version is not here
/// yet and that its app id belongs to the same place, and finds the app it was
/// customized from. With `storing`, no other version of the app can be stored
/// until the transaction ends.
async fn require_new_version(
	f: &Federation,
	access: &mut Access,
	builtins: &[BuiltinAppPackage],
	manifest: &AppManifest,
	customized_from: Option<&str>,
	listing: Option<&ListingOrigin>,
	storing: bool,
) -> TenantAppsResult<Option<listings::Lineage>> {
	// The distribution lock comes before the app's, and before every Registry
	// read. The lineage of a customized app may need it too.
	if let Some(listing) = listing {
		listings::recheck(f, access, listing).await?;
	} else if customized_from.is_some() {
		storage::lock(access.tx.native_mut(), false).await?;
	}
	require_marketplace_install(access).await?;
	let tenant = access.identity.tenant.clone();
	if storing {
		repository::lock_app(&mut **access.tx, &tenant, &manifest.id).await?;
	}
	let versions =
		repository::list_app_versions(access.tx.native_mut(), &tenant, &manifest.id).await?;
	if versions
		.iter()
		.any(|version| version.manifest.version == manifest.version)
	{
		return Err(TenantAppsError::conflict(
			"VERSION_EXISTS",
			format!(
				"app version '{}@{}' is already installed",
				manifest.id, manifest.version
			),
		));
	}
	listings::require_same_place(&versions, &manifest.id, listing)?;
	if listing.is_some() {
		return Ok(None);
	}
	listings::lineage(
		f,
		access,
		builtins,
		&versions,
		&manifest.id,
		customized_from,
	)
	.await
}

/// The package file that holds the manifest.
const MANIFEST_FILE: &str = "app.json";

/// A text file of a package whose files are UTF-8 text or `base64:` bytes.
pub(crate) fn package_text(
	files: &BTreeMap<String, String>,
	path: &str,
) -> aidash_domain::Result<String> {
	let refuse = |why: &str| aidash_domain::Error::Invalid(format!("package file '{path}' {why}"));
	let raw = files.get(path).ok_or_else(|| refuse("is missing"))?;
	match raw.strip_prefix("base64:") {
		None => Ok(raw.clone()),
		Some(encoded) => {
			let bytes = STANDARD
				.decode(encoded.trim())
				.map_err(|_| refuse("has an invalid base64 payload"))?;
			String::from_utf8(bytes).map_err(|_| refuse("must be UTF-8 text"))
		}
	}
}

/// Makes `app.json` say what the checked `manifest` says. The App Pod reads the
/// file, so one that says something else would run what nobody checked. A file
/// that already agrees keeps its own layout.
fn settle_manifest_file(
	manifest: &AppManifest,
	files: &mut BTreeMap<String, String>,
) -> aidash_domain::Result<()> {
	let packaged = package_text(files, MANIFEST_FILE)
		.ok()
		.and_then(|text| serde_json::from_str::<AppManifest>(&text).ok());
	if packaged.as_ref() != Some(manifest) {
		let text = serde_json::to_string_pretty(manifest)
			.map_err(|error| aidash_domain::Error::Invalid(error.to_string()))?;
		files.insert(MANIFEST_FILE.into(), format!("{text}\n"));
	}
	Ok(())
}

/// Checks a package's manifest, its file list and its Duty templates.
pub(crate) fn check_package(
	manifest: &AppManifest,
	files: &BTreeMap<String, String>,
	cdn_allowlist: &[String],
	source: AppSource,
) -> aidash_application::Result<ValidatedPackage> {
	let paths: Vec<String> = files.keys().cloned().collect();
	let validated = validate_package_bundle(manifest, &paths, cdn_allowlist, source)?;
	AppDutyTemplate::read_all(&validated.manifest, |path| package_text(files, path))?;
	Ok(validated)
}

pub async fn install_marketplace_package(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	cdn_allowlist: &[String],
	bundle: MarketplacePackageBundle,
) -> TenantAppsResult<TenantAppSummaryDto> {
	store_app_package(outside, f, identity, builtins, cdn_allowlist, bundle, None).await
}

/// Checks a package, runs its bundled tools' example tests and stores it as an
/// app version for approval. `listing` is where the Marketplace offers it.
pub(super) async fn store_app_package(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	cdn_allowlist: &[String],
	mut bundle: MarketplacePackageBundle,
	listing: Option<ListingOrigin>,
) -> TenantAppsResult<TenantAppSummaryDto> {
	let validated = check_package(
		&bundle.manifest,
		&bundle.files,
		cdn_allowlist,
		AppSource::Marketplace,
	)
	.map_err(|error| TenantAppsError::invalid("INVALID_PACKAGE", error.to_string()))?;
	settle_manifest_file(&validated.manifest, &mut bundle.files)
		.map_err(|error| TenantAppsError::invalid("INVALID_PACKAGE", error.to_string()))?;

	let static_prefix = format!("{}/", validated.manifest.static_dir);
	let mut static_assets_b64 = BTreeMap::new();
	let mut tool_sources = BTreeMap::new();
	for (path, raw_content) in &bundle.files {
		if !is_safe_relative_path(path) {
			return Err(TenantAppsError::invalid(
				"INVALID_PACKAGE",
				format!("unsafe package file path '{path}'"),
			));
		}
		if let Some(rel) = path.strip_prefix(&static_prefix) {
			let bytes = if let Some(b64) = raw_content.strip_prefix("base64:") {
				STANDARD.decode(b64.trim()).map_err(|_| {
					TenantAppsError::invalid(
						"INVALID_PACKAGE",
						format!("invalid base64 payload for static asset '{path}'"),
					)
				})?
			} else {
				raw_content.as_bytes().to_vec()
			};
			static_assets_b64.insert(rel.to_owned(), STANDARD.encode(bytes));
		}
		if validated
			.manifest
			.bundled_tools
			.iter()
			.any(|tool| tool.entry == *path)
		{
			let text = package_text(&bundle.files, path)
				.map_err(|error| TenantAppsError::invalid("INVALID_PACKAGE", error.to_string()))?;
			tool_sources.insert(path.clone(), text);
		}
	}

	let app_id = validated.manifest.id.clone();
	let now = Utc::now();
	let tools = bundled_tool_entries(&validated.manifest, f.config.deployment.as_str(), |path| {
		tool_sources.get(path).cloned()
	})
	.map_err(|error| TenantAppsError::invalid("INVALID_PACKAGE", error.to_string()))?;
	scoped(outside, f, identity, async |access| {
		require_new_version(
			f,
			access,
			builtins,
			&validated.manifest,
			bundle.customized_from.as_deref(),
			listing.as_ref(),
			false,
		)
		.await
		.map(drop)
	})
	.await?;
	// A bundled tool is an ordinary Script tool, so importing the app runs its
	// example tests (#1657 d30). Nothing is stored unless every one passes.
	let mut tested = Vec::with_capacity(tools.len());
	for tool in &tools {
		let version = EntityRef::from(tool);
		let config = ScriptToolConfig::from_tool(&tool.config)
			.map_err(Error::from)?
			.ok_or_else(|| Error::Internal("a bundled tool is not a Script tool".into()))?;
		let gate =
			test_script_version(outside, &f.store, &identity.tenant, &version, &config).await?;
		tested.push((version, gate));
	}
	// The gates keep the packages from collection until the version commits.
	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let lineage = require_new_version(
			f,
			access,
			builtins,
			&validated.manifest,
			bundle.customized_from.as_deref(),
			listing.as_ref(),
			true,
		)
		.await?;
		for (version, gate) in &mut tested {
			record_script_version(access, version, gate).await?;
		}
		let (customized_from, base_files) = lineage
			.map(|lineage| (lineage.from, lineage.base_files))
			.unzip();
		let stored = StoredAppVersion {
			version_id: Uuid::now_v7(),
			source: AppSource::Marketplace,
			manifest: validated.manifest.clone(),
			approved: false,
			approved_at: None,
			chosen_agents: Default::default(),
			withdrawn: false,
			withdrawn_at: None,
			withdrawn_reason: None,
			viewer_access: ViewerAccess::AllMembers,
			allowed_nodes: None,
			package_ref: match &listing {
				Some(listing) => format!("marketplace://{}", listing.key),
				None => format!(
					"marketplace-file://{}@{}",
					validated.manifest.id, validated.manifest.version
				),
			},
			manifest_digest: validated.manifest_digest,
			static_assets_b64,
			bundled_tool_sources: tool_sources,
			package_files: bundle.files.clone(),
			customized_from,
			base_files: base_files.unwrap_or_default(),
			listing: listing.clone(),
			created_at: now,
		};
		if !repository::insert_app_version(&mut **access.tx, &tenant, &stored).await? {
			// The app's own versions were checked above, so this is an Agent, a
			// tool or another kind of definition.
			return Err(TenantAppsError::conflict(
				"REGISTRY_ID_TAKEN",
				format!(
					"the Registry has another entry '{}@{}'; choose another app id",
					stored.manifest.id, stored.manifest.version
				),
			));
		}
		Ok(())
	})
	.await?;
	drop(tested);
	get_tenant_app(outside, f, identity, builtins, &app_id).await
}

pub async fn list_placements(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	node: Option<&str>,
) -> TenantAppsResult<Vec<AppPlacementDto>> {
	let filter_node = node.map(NodeName::parse).transpose().map_err(Error::from)?;
	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let mut viewer = Viewer::of(access).await?;
		let placements = repository::list_placements_for_tenant(&mut **access.tx, &tenant).await?;
		let labels = repository::list_app_preview_labels(access.tx.native_mut(), &tenant).await?;
		let pinned =
			repository::list_pinned_ids(&mut **access.tx, &tenant, &viewer.subject).await?;
		let last_opened =
			repository::list_last_opened_map(&mut **access.tx, &tenant, &viewer.subject).await?;
		let serving_rows = repository::list_serving_versions(&mut **access.tx, &tenant).await?;
		let serving_map: BTreeMap<String, ServingVersionRecord> = serving_rows
			.into_iter()
			.map(|row| (row.app_id.clone(), row))
			.collect();
		let marketplace_versions =
			repository::list_all_app_versions(access.tx.native_mut(), &tenant).await?;
		let mut out = Vec::new();
		for placement in placements {
			if !viewer
				.sees(access, builtins, &placement, filter_node.as_ref())
				.await?
			{
				continue;
			}
			let builtin = builtins::find_builtin(builtins, &placement.spec.app_id);
			let app_name = builtin
				.map(|pkg| pkg.manifest.name.as_str())
				.or_else(|| {
					marketplace_versions
						.iter()
						.rev()
						.find(|v| v.manifest.id == placement.spec.app_id)
						.map(|v| v.manifest.name.as_str())
				})
				.unwrap_or(placement.spec.app_id.as_str());
			let serving_row = serving_map.get(&placement.spec.app_id);
			let serving =
				serving_dto_for_app(&tenant, &placement.spec.app_id, builtin, serving_row);
			out.push(placement_dto(
				f,
				&placement,
				app_name,
				labels.get(&placement.spec.id),
				pinned.contains(&placement.spec.id),
				last_opened.get(&placement.spec.id).copied(),
				serving.as_ref(),
				serving_row.map(|r| r.pod_status.as_str()),
			));
		}
		Ok(out)
	})
	.await
}

pub async fn get_placement(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	placement_id: Uuid,
) -> TenantAppsResult<AppPlacementDto> {
	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let viewer = access.identity.subject.clone();
		let placement = repository::get_placement(&mut **access.tx, &tenant, placement_id)
			.await?
			.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
		if !Viewer::of(access)
			.await?
			.sees(access, builtins, &placement, None)
			.await?
		{
			return Err(TenantAppsError::Server(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			)));
		}
		let envelope = resolve_app_envelope(
			access.tx.native_mut(),
			&tenant,
			builtins,
			&placement.spec.app_id,
		)
		.await?;
		let label =
			repository::get_app_preview_label(access.tx.native_mut(), &tenant, placement_id)
				.await?
				.map(|(_, label)| label);
		let pinned = repository::list_pinned_ids(&mut **access.tx, &tenant, &viewer)
			.await?
			.contains(&placement_id);
		let last_opened = repository::list_last_opened_map(&mut **access.tx, &tenant, &viewer)
			.await?
			.get(&placement_id)
			.copied();
		let serving_row =
			repository::get_serving_version(&mut **access.tx, &tenant, &placement.spec.app_id)
				.await?;
		let builtin = builtins::find_builtin(builtins, &placement.spec.app_id);
		let serving = serving_dto_for_app(
			&tenant,
			&placement.spec.app_id,
			builtin,
			serving_row.as_ref(),
		);
		Ok(placement_dto(
			f,
			&placement,
			&envelope.name,
			label.as_ref(),
			pinned,
			last_opened,
			serving.as_ref(),
			serving_row.as_ref().map(|r| r.pod_status.as_str()),
		))
	})
	.await
}

pub async fn create_placement(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	input: CreatePlacementRequest,
) -> TenantAppsResult<AppPlacementDto> {
	let node = match (input.scope, input.node.as_deref()) {
		(PlacementScopeKind::Node, Some(raw)) => Some(NodeName::parse(raw).map_err(Error::from)?),
		(PlacementScopeKind::Node, None) => {
			return Err(TenantAppsError::invalid(
				"MISSING_NODE",
				"node placement requires a node name",
			));
		}
		(PlacementScopeKind::Tenant, Some(_)) => {
			return Err(TenantAppsError::invalid(
				"UNEXPECTED_NODE",
				"tenant placement must not specify a node name",
			));
		}
		(PlacementScopeKind::Tenant, None) => None,
	};
	let requested_allowed = match input.scope {
		PlacementScopeKind::Node => {
			if !input.allowed_nodes.is_empty() {
				return Err(TenantAppsError::invalid(
					"UNEXPECTED_ALLOWED_NODES",
					"node placement must not specify allowed_nodes",
				));
			}
			None
		}
		PlacementScopeKind::Tenant => {
			parse_allowed_nodes_opt(&input.allowed_nodes).map_err(TenantAppsError::Server)?
		}
	};
	let requested_access = input
		.viewer_restriction
		.map(ViewerRestrictionDto::into_viewer_access)
		.unwrap_or(ViewerAccess::AllMembers);

	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let actor = access.identity.subject.clone();
		let now = Utc::now();
		require_manage_placement(access, input.scope, node.as_ref()).await?;
		let envelope =
			resolve_app_envelope(access.tx.native_mut(), &tenant, builtins, &input.app_id).await?;
		if input.scope == PlacementScopeKind::Tenant && input.app_id == "aidash.collection-view" {
			return Err(TenantAppsError::invalid(
				"UNSUPPORTED_SCOPE",
				"Collection View requires a node placement",
			));
		}
		if envelope.withdrawn {
			return Err(TenantAppsError::withdrawn(format!(
				"app '{}' has been withdrawn",
				input.app_id
			)));
		}
		if envelope.source == AppSource::Marketplace && !envelope.approved {
			return Err(TenantAppsError::conflict(
				"APP_NOT_APPROVED",
				format!("marketplace app '{}' is not approved", input.app_id),
			));
		}
		let viewer_access = narrow_viewer_access(&envelope.viewer_access, &requested_access)
			.map_err(Error::from)?;
		let allowed_nodes = match input.scope {
			PlacementScopeKind::Node => None,
			PlacementScopeKind::Tenant => {
				narrow_allowed_nodes(envelope.allowed_nodes.as_ref(), requested_allowed.as_ref())
					.map_err(Error::from)?
			}
		};
		let settings_errors =
			validate_placement_settings(&envelope.settings_schema, &input.settings);
		if !settings_errors.is_empty() {
			return Err(TenantAppsError::SettingsValidation(settings_errors));
		}
		let spec = PlacementSpec {
			id: Uuid::now_v7(),
			tenant: tenant.clone(),
			app_id: input.app_id.clone(),
			scope: input.scope,
			node,
			name: input.name,
			pinned: false,
			always_on: false,
			settings: input.settings,
			viewer_access,
			allowed_nodes,
		};
		spec.validate().map_err(Error::from)?;
		envelope.approvals.bound(&spec)?;
		let stored = StoredPlacement {
			spec: spec.clone(),
			source: envelope.source,
			revision: 1,
			created_by: actor.clone(),
			created_at: now,
			updated_by: actor.clone(),
			updated_at: now,
		};
		repository::insert_placement(&mut **access.tx, &stored).await?;
		let (_, label) =
			repository::ensure_app_preview_origin(access.tx.native_mut(), &tenant, spec.id, &actor)
				.await?;
		let change = StoredPlacementChange {
			id: Uuid::now_v7(),
			placement_id: spec.id,
			app_id: spec.app_id.clone(),
			action: "created".to_owned(),
			actor,
			changed_at: now,
			summary: summarize_change(PlacementAuditAction::Created, true, true, true),
			settings_changed: true,
			restriction_changed: !matches!(spec.viewer_access, ViewerAccess::AllMembers)
				|| spec.allowed_nodes.is_some(),
			before_spec: None,
			after_spec: Some(serde_json::to_value(&spec).map_err(Error::from)?),
		};
		repository::insert_placement_change(&mut **access.tx, &tenant, &change).await?;
		let serving_row =
			repository::get_serving_version(&mut **access.tx, &tenant, &spec.app_id).await?;
		let builtin = builtins::find_builtin(builtins, &spec.app_id);
		let serving = serving_dto_for_app(&tenant, &spec.app_id, builtin, serving_row.as_ref());
		Ok(placement_dto(
			f,
			&stored,
			&envelope.name,
			Some(&label),
			false,
			None,
			serving.as_ref(),
			serving_row.as_ref().map(|r| r.pod_status.as_str()),
		))
	})
	.await
}

pub async fn update_placement(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	placement_id: Uuid,
	input: UpdatePlacementRequest,
) -> TenantAppsResult<AppPlacementDto> {
	scoped_narrowing(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let actor = access.identity.subject.clone();
		let now = Utc::now();
		let existing =
			repository::get_placement_for_update(&mut **access.tx, &tenant, placement_id)
				.await?
				.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
		require_manage_placement(access, existing.spec.scope, existing.spec.node.as_ref()).await?;
		if let Some(expected) = input.expected_revision
			&& expected != existing.revision
		{
			return Err(TenantAppsError::conflict(
				"REVISION_CONFLICT",
				format!(
					"expected revision {expected}, but current revision is {}",
					existing.revision
				),
			));
		}
		let envelope = resolve_app_envelope(
			access.tx.native_mut(),
			&tenant,
			builtins,
			&existing.spec.app_id,
		)
		.await?;
		if envelope.withdrawn {
			return Err(TenantAppsError::withdrawn(format!(
				"app '{}' has been withdrawn",
				existing.spec.app_id
			)));
		}
		let mut after = existing.spec.clone();
		let mut name_changed = false;
		let mut settings_changed = false;
		let mut restriction_changed = false;
		if let Some(name) = input.name
			&& name != after.name
		{
			after.name = name;
			name_changed = true;
		}
		if let Some(settings) = input.settings {
			let errors = validate_placement_settings(&envelope.settings_schema, &settings);
			if !errors.is_empty() {
				return Err(TenantAppsError::SettingsValidation(errors));
			}
			settings_changed = settings != after.settings;
			after.settings = settings;
		}
		if let Some(restriction_opt) = input.viewer_restriction {
			let requested = restriction_opt
				.map(ViewerRestrictionDto::into_viewer_access)
				.unwrap_or(ViewerAccess::AllMembers);
			let narrowed =
				narrow_viewer_access(&envelope.viewer_access, &requested).map_err(Error::from)?;
			restriction_changed |= narrowed != after.viewer_access;
			after.viewer_access = narrowed;
		}
		if let Some(raw_allowed) = input.allowed_nodes {
			let parsed = parse_allowed_nodes_opt(&raw_allowed)?;
			let narrowed = match after.scope {
				PlacementScopeKind::Node => {
					if parsed.is_some() {
						return Err(TenantAppsError::invalid(
							"UNEXPECTED_ALLOWED_NODES",
							"node placement must not specify allowed_nodes",
						));
					}
					None
				}
				PlacementScopeKind::Tenant => {
					narrow_allowed_nodes(envelope.allowed_nodes.as_ref(), parsed.as_ref())
						.map_err(Error::from)?
				}
			};
			restriction_changed |= narrowed != after.allowed_nodes;
			after.allowed_nodes = narrowed;
		}
		after.validate().map_err(Error::from)?;
		envelope.approvals.bound(&after)?;
		let updated = StoredPlacement {
			spec: after.clone(),
			source: existing.source,
			revision: existing.revision + 1,
			created_by: existing.created_by,
			created_at: existing.created_at,
			updated_by: actor.clone(),
			updated_at: now,
		};
		repository::update_placement(&mut **access.tx, &updated).await?;
		let change = StoredPlacementChange {
			id: Uuid::now_v7(),
			placement_id: after.id,
			app_id: after.app_id.clone(),
			action: "updated".to_owned(),
			actor: actor.clone(),
			changed_at: now,
			summary: summarize_change(
				PlacementAuditAction::Updated,
				settings_changed,
				restriction_changed,
				name_changed,
			),
			settings_changed,
			restriction_changed,
			before_spec: Some(serde_json::to_value(&existing.spec).map_err(Error::from)?),
			after_spec: Some(serde_json::to_value(&after).map_err(Error::from)?),
		};
		repository::insert_placement_change(&mut **access.tx, &tenant, &change).await?;
		let (_, label) = repository::ensure_app_preview_origin(
			access.tx.native_mut(),
			&tenant,
			after.id,
			&actor,
		)
		.await?;
		let pinned = repository::list_pinned_ids(&mut **access.tx, &tenant, &actor)
			.await?
			.contains(&after.id);
		let last_opened = repository::list_last_opened_map(&mut **access.tx, &tenant, &actor)
			.await?
			.get(&after.id)
			.copied();
		let serving_row =
			repository::get_serving_version(&mut **access.tx, &tenant, &after.app_id).await?;
		let builtin = builtins::find_builtin(builtins, &after.app_id);
		let serving = serving_dto_for_app(&tenant, &after.app_id, builtin, serving_row.as_ref());
		Ok(placement_dto(
			f,
			&updated,
			&envelope.name,
			Some(&label),
			pinned,
			last_opened,
			serving.as_ref(),
			serving_row.as_ref().map(|r| r.pod_status.as_str()),
		))
	})
	.await
}

pub async fn delete_placement(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	placement_id: Uuid,
) -> TenantAppsResult<()> {
	scoped_narrowing(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let actor = access.identity.subject.clone();
		let now = Utc::now();
		let existing =
			repository::get_placement_for_update(&mut **access.tx, &tenant, placement_id)
				.await?
				.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
		require_manage_placement(access, existing.spec.scope, existing.spec.node.as_ref()).await?;
		let change = StoredPlacementChange {
			id: Uuid::now_v7(),
			placement_id: existing.spec.id,
			app_id: existing.spec.app_id.clone(),
			action: "removed".to_owned(),
			actor,
			changed_at: now,
			summary: summarize_change(PlacementAuditAction::Removed, false, false, false),
			settings_changed: false,
			restriction_changed: false,
			before_spec: Some(serde_json::to_value(&existing.spec).map_err(Error::from)?),
			after_spec: None,
		};
		repository::insert_placement_change(&mut **access.tx, &tenant, &change).await?;
		repository::delete_placement(&mut **access.tx, &tenant, placement_id).await?;
		Ok(())
	})
	.await
}

pub async fn list_placement_audit(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	placement_id: Uuid,
) -> TenantAppsResult<Vec<PlacementAuditEntryDto>> {
	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		if let Some(placement) =
			repository::get_placement(&mut **access.tx, &tenant, placement_id).await?
		{
			if !Viewer::of(access)
				.await?
				.sees(access, builtins, &placement, None)
				.await?
			{
				return Err(TenantAppsError::Server(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				)));
			}
		} else {
			require_tenant_admin(access).await?;
		}
		let rows =
			repository::list_placement_changes(&mut **access.tx, &tenant, placement_id).await?;
		Ok(rows
			.into_iter()
			.map(|row| PlacementAuditEntryDto {
				id: row.id,
				placement_id: row.placement_id,
				actor: row.actor,
				changed_at: row.changed_at,
				summary: row.summary,
				settings_changed: row.settings_changed,
				restriction_changed: row.restriction_changed,
			})
			.collect())
	})
	.await
}

pub async fn issue_placement_ticket(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	placement_id: Uuid,
	sub_path: &str,
	request_origin: &str,
) -> TenantAppsResult<AppTicketResponseDto> {
	let sub_path = if sub_path.trim().is_empty() {
		"/"
	} else {
		sub_path.trim()
	};
	if !landing_path_is_safe(sub_path) {
		return Err(TenantAppsError::invalid(
			"INVALID_PATH",
			"app ticket landing path must be a safe relative path",
		));
	}
	let origin = canonical_origin(request_origin).map_err(Error::from)?;
	let preview_cfg =
		f.config.preview.as_ref().ok_or_else(|| {
			TenantAppsError::preview_unavailable("preview domain is not configured")
		})?;

	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let viewer = access.identity.subject.clone();
		let credential_id = access.identity.credential_id;
		let now = Utc::now();
		let placed = repository::get_placement(&mut **access.tx, &tenant, placement_id).await?;
		let (placement, trial) = match placed {
			Some(placement) => (placement, None),
			None => {
				let trial = trials::load(access, placement_id)
					.await?
					.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
				(trial.placement, Some(trial.version.manifest.version))
			}
		};
		// Loading a trial checked its owner. The approvals of the version in
		// service say nothing about the version it shows.
		if trial.is_none()
			&& !Viewer::of(access)
				.await?
				.opens(access, builtins, &placement, None)
				.await?
		{
			return Err(TenantAppsError::Server(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			)));
		}
		let app_id = &placement.spec.app_id;
		let builtin = builtins::find_builtin(builtins, app_id);
		let serving_row =
			repository::get_serving_version(&mut **access.tx, &tenant, app_id).await?;
		let pod_status = match &trial {
			Some(version) => pod_runtime::status(&tenant, app_id, version).to_owned(),
			None => match serving_dto_for_app(&tenant, app_id, builtin, serving_row.as_ref()) {
				Some(serving) => serving.pod_status,
				None => {
					return Err(TenantAppsError::withdrawn(match serving_row {
						Some(row) if row.pod_status == "withdrawn" => {
							"this app version has been withdrawn and is unavailable"
						}
						_ => "no serving version is selected for this app",
					}));
				}
			},
		};
		let (preview_id, label) = repository::ensure_app_preview_origin(
			access.tx.native_mut(),
			&tenant,
			placement_id,
			&viewer,
		)
		.await?;
		let secret = PreviewSecret::generate().map_err(Error::from)?;
		let expires_at = now + Duration::seconds(TICKET_SECONDS);
		repository::insert_app_preview_ticket(
			access.tx.native_mut(),
			&tenant,
			preview_id,
			&viewer,
			credential_id,
			&origin,
			&secret.digest(),
			expires_at,
		)
		.await?;
		// The Pod of a trial is not started ahead.
		if trial.is_none() {
			repository::record_recent_open(
				&mut **access.tx,
				&tenant,
				&viewer,
				placement_id,
				app_id,
				now,
			)
			.await?;
		}
		let host = label.host(&preview_cfg.domain);
		let app_origin = preview_origin_for(f, Some(&label));
		let landing = (sub_path != "/").then_some(sub_path);
		Ok(AppTicketResponseDto {
			url: ticket_url(&host, preview_cfg.public_port, &secret, landing),
			origin: app_origin,
			expires_at,
			pod_status,
		})
	})
	.await
}

pub async fn set_placement_pin(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	placement_id: Uuid,
	pinned: bool,
) -> TenantAppsResult<AppPlacementDto> {
	scoped(outside, f, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		let viewer = access.identity.subject.clone();
		let now = Utc::now();
		let placement = repository::get_placement(&mut **access.tx, &tenant, placement_id)
			.await?
			.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
		if !Viewer::of(access)
			.await?
			.opens(access, builtins, &placement, None)
			.await?
		{
			return Err(TenantAppsError::Server(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			)));
		}
		if pinned {
			repository::set_pin(&mut **access.tx, &tenant, &viewer, placement_id, now).await?;
		} else {
			repository::clear_pin(&mut **access.tx, &tenant, &viewer, placement_id).await?;
		}
		Ok(())
	})
	.await?;
	get_placement(outside, f, identity, builtins, placement_id).await
}

/// Pre-warms App Pods for apps opened by `identity.subject` within the last 7 days (#1658 d17).
pub async fn warm_recent_placements(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	node: Option<&str>,
) -> TenantAppsResult<()> {
	let filter_node = node.map(NodeName::parse).transpose().map_err(Error::from)?;
	let targets = scoped(outside, f, identity, async |access| {
		let tenant = identity.tenant.clone();
		let since = Utc::now() - Duration::days(RECENT_WARM_DAYS);
		let mut viewer = Viewer::of(access).await?;
		let recents =
			repository::list_recent_opens_since(&mut **access.tx, &tenant, &viewer.subject, since)
				.await?;
		let mut seen_apps = BTreeSet::new();
		let mut targets = Vec::new();
		for recent in recents {
			if !seen_apps.insert(recent.app_id.clone()) {
				continue;
			}
			let Some(placement) =
				repository::get_placement(&mut **access.tx, &tenant, recent.placement_id).await?
			else {
				continue;
			};
			if !viewer
				.opens(access, builtins, &placement, filter_node.as_ref())
				.await?
			{
				continue;
			}
			let app = placement.spec.app_id;
			let serving = repository::get_serving_version(&mut **access.tx, &tenant, &app).await?;
			let version = match builtins::find_builtin(builtins, &app) {
				Some(package) => Some(package.manifest.version.clone()),
				None => serving.and_then(|row| row.version),
			};
			if let Some(version) = version {
				targets.push(WarmApp { app, version });
			}
		}
		Ok(targets)
	})
	.await?;
	pod_runtime::warm(&identity.tenant, targets);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::app_api::PlacementScope;

	#[test]
	fn the_packaged_manifest_says_what_was_checked() {
		let manifest: AppManifest = serde_json::from_value(serde_json::json!({
			"schema_version": 1, "id": "acme.board", "version": "1.0.0", "name": "Board",
			"source": "marketplace", "entry": "server.ts", "declared_effects": ["records:read"],
			"settings_schema": { "type": "object" },
		}))
		.unwrap();
		let settled = |text: Option<String>| {
			let mut files: BTreeMap<_, _> = text
				.map(|text| (MANIFEST_FILE.to_owned(), text))
				.into_iter()
				.collect();
			settle_manifest_file(&manifest, &mut files).unwrap();
			files.remove(MANIFEST_FILE).unwrap()
		};
		let same = serde_json::to_string(&manifest).unwrap();
		assert_eq!(settled(Some(same.clone())), same);
		let other = same.replace("records:read", "records:write");
		assert_ne!(other, same);
		for packaged in [None, Some("{}".into()), Some(other)] {
			let text = settled(packaged);
			assert_eq!(
				serde_json::from_str::<AppManifest>(&text).unwrap(),
				manifest
			);
		}
	}

	#[test]
	fn viewer_token_round_trips_and_strips_write_effects_for_reads() {
		let key = derive_viewer_token_key(&[7_u8; 32]).unwrap();
		let full = DeclaredEffects::new([
			DeclaredEffect::RecordsRead,
			DeclaredEffect::RecordsWrite,
			DeclaredEffect::Notify,
			DeclaredEffect::EventsEmit,
			DeclaredEffect::Agent("triage".into()),
		]);
		let narrowed = narrow_effects_for_method(&full, true);
		assert!(narrowed.allows_records_read());
		assert!(!narrowed.allows_records_write());
		assert!(!narrowed.allows_notify());
		assert!(!narrowed.allows_events_emit());
		assert!(!narrowed.allows_agent("triage"));

		let now = 1_700_000_000;
		let claims = AppTokenClaims {
			tenant: "acme".into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::nil()),
			app: Some(EntityRef {
				id: "aidash://apps/board".into(),
				version: "1.0.0".into(),
			}),
			placement: Some(PlacementScope::Node {
				placement_id: Some(Uuid::nil()),
				node: NodeName::parse("calm-river-abcd1234").unwrap(),
			}),
			placement_settings: Value::Object(Default::default()),
			node: None,
			declared_effects: narrowed,
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: now + VIEWER_TOKEN_SECONDS,
		};
		let token = mint_viewer_token(&key, &claims).unwrap();
		let decoded = verify_viewer_token(&key, &token, now).unwrap();
		assert_eq!(decoded, claims);
		assert!(verify_viewer_token(&key, &token, now + VIEWER_TOKEN_SECONDS).is_err());
	}
}
