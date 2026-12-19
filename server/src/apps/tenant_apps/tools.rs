//! Tenant Configurator tool handlers: `app_find`, `app_request`, and `app_place` (#1658 d12, d34).
//!
//! No Configurator tool may choose, change, or roll back an app's `serving_version`.
use super::{
	builtins::{self, BuiltinAppPackage},
	repository,
	service::{
		self, CreatePlacementRequest, TenantAppsError, UpdatePlacementRequest, ViewerRestrictionDto,
	},
};
use crate::{
	apps::identity::services::{access::Access, configurator::Caller},
	federation::Federation,
};
use aidash_domain::{
	apps::{AppSource, PlacementScopeKind},
	identity::tenant_administration::{COLLECTION, MARKETPLACE_INSTALL, NODE_READ},
	nodes::NodeName,
};
use chrono::Utc;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppFindInput {
	#[serde(default)]
	query: Option<String>,
	#[serde(default)]
	source: Option<AppSource>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppRequestInput {
	app_id: String,
	version: String,
	node: String,
	#[serde(default)]
	reason: Option<String>,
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

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum AppPlaceInput {
	Create {
		app_id: String,
		scope: PlacementScopeKind,
		#[serde(default)]
		node: Option<String>,
		#[serde(default)]
		allowed_nodes: Vec<String>,
		name: String,
		settings: Value,
		#[serde(default)]
		viewer_restriction: Option<ViewerRestrictionDto>,
	},
	Update {
		placement_id: Uuid,
		#[serde(default)]
		name: Option<String>,
		#[serde(default)]
		allowed_nodes: Option<Vec<String>>,
		#[serde(default)]
		settings: Option<Value>,
		#[serde(default, deserialize_with = "deserialize_double_option")]
		viewer_restriction: Option<Option<ViewerRestrictionDto>>,
		#[serde(default)]
		expected_revision: Option<i64>,
	},
	Remove {
		placement_id: Uuid,
	},
}

fn map_error(err: TenantAppsError) -> aidash_application::Error {
	match err {
		TenantAppsError::SettingsValidation(errors) => aidash_application::Error::Invalid(
			json!({
				"code": "INVALID_SETTINGS",
				"errors": errors,
			})
			.to_string(),
		),
		TenantAppsError::Code { code, message, .. } => aidash_application::Error::Invalid(
			json!({ "code": code, "message": message }).to_string(),
		),
		TenantAppsError::Server(server) => server.into(),
	}
}

/// Dispatches `app_find`, `app_request`, or `app_place` on behalf of the
/// Tenant Configurator acting as the administrator in its Thread.
pub(crate) async fn execute(
	f: &Federation,
	run: &aidash_domain::Run,
	builtins: &[BuiltinAppPackage],
	name: &str,
	input: Value,
) -> aidash_application::Result<Value> {
	let caller = Caller::from_run(f, run).await?;
	let identity = caller.actor();
	let crate::authorization::identity::Actor::Subject(subject_identity) = identity else {
		return Err(aidash_application::Error::Forbidden);
	};
	caller
		.during(async {
			match name {
				"app_find" => handle_app_find(f, &subject_identity, builtins, input).await,
				"app_request" => handle_app_request(f, &subject_identity, builtins, input).await,
				"app_place" => handle_app_place(f, &subject_identity, builtins, input).await,
				other => Err(aidash_application::Error::Invalid(format!(
					"unknown Tenant App tool '{other}'"
				))),
			}
		})
		.await
}

async fn handle_app_find(
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	input: Value,
) -> aidash_application::Result<Value> {
	let parsed: AppFindInput = serde_json::from_value(input)?;
	let needle = parsed
		.query
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(str::to_ascii_lowercase);
	let apps = service::list_tenant_apps(f, identity, builtins, None)
		.await
		.map_err(map_error)?;
	let matches: Vec<Value> = apps
		.into_iter()
		.filter(|app| parsed.source.is_none_or(|src| app.source == src))
		.filter(|app| match &needle {
			None => true,
			Some(q) => {
				app.id.to_ascii_lowercase().contains(q)
					|| app
						.name
						.values()
						.any(|v| v.to_ascii_lowercase().contains(q))
					|| app
						.description
						.values()
						.any(|v| v.to_ascii_lowercase().contains(q))
			}
		})
		.map(|app| {
			json!({
				"app_id": app.id,
				"source": app.source,
				"name": app.name,
				"description": app.description,
				"versions": app.versions,
				"serving_version": app.serving.map(|s| s.version),
			})
		})
		.collect();
	Ok(json!({ "apps": matches }))
}

async fn handle_app_request(
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	input: Value,
) -> aidash_application::Result<Value> {
	let parsed: AppRequestInput = serde_json::from_value(input)?;
	if builtins::find_builtin(builtins, &parsed.app_id).is_some() {
		return Err(aidash_application::Error::Invalid(
			"built-in apps do not require a Catalog Approval Request".into(),
		));
	}
	let node = NodeName::parse(&parsed.node)?;
	let mut access = Access::begin(&f.store, identity).await?;
	let tenant = access.identity.tenant.clone();
	let requester = access.identity.subject.clone();
	let now = Utc::now();
	let reason = parsed
		.reason
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.unwrap_or("Requested via Tenant Configurator")
		.to_owned();
	let outcome: crate::Result<Value> = async {
		let node_res = access.node_resource(&node).await?;
		access.require(&node_res, NODE_READ).await?;
		let registry_res = access.resource(
			"registry",
			format!("app/{COLLECTION}"),
			json!({ "kind": "app" }),
		);
		access.require(&registry_res, MARKETPLACE_INSTALL).await?;
		let stored = repository::get_app_version(
			access.tx.native_mut(),
			&tenant,
			&parsed.app_id,
			&parsed.version,
		)
		.await?
		.ok_or_else(|| {
			crate::Error::NotFound(format!(
				"marketplace app '{}@{}' is not installed in the Registry",
				parsed.app_id, parsed.version
			))
		})?;
		if stored.source != AppSource::Marketplace {
			return Err(crate::Error::Invalid(
				"only Marketplace app versions can be requested for approval".into(),
			));
		}
		if stored.withdrawn {
			return Err(crate::Error::Conflict(format!(
				"app '{}@{}' has been withdrawn",
				parsed.app_id, parsed.version
			)));
		}
		if stored.approved {
			return Ok(json!({
				"status": "already_approved",
				"app_id": parsed.app_id,
				"version": parsed.version,
			}));
		}
		let request_id = Uuid::now_v7();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("catalog_approval_requests"))
			.columns(
				[
					"id",
					"tenant",
					"node",
					"root_id",
					"root_version",
					"requester",
					"reason",
					"closure_digest",
					"state",
					"decline_reason",
					"decided_by",
					"created_at",
					"updated_at",
					"revision",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(request_id))
					.expr(Expr::value(tenant))
					.expr(Expr::value(node.as_str().to_owned()))
					.expr(Expr::value(parsed.app_id.clone()))
					.expr(Expr::value(parsed.version.clone()))
					.expr(Expr::value(requester))
					.expr(Expr::value(reason))
					.expr(Expr::value(stored.manifest_digest))
					.expr(Expr::value("open"))
					.expr(Expr::cust("NULL"))
					.expr(Expr::cust("NULL"))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(Expr::value(1_i64))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		access
			.tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(reinhardt::core::exception::Error::from)?;
		Ok(json!({
			"status": "requested",
			"request_id": request_id,
			"app_id": parsed.app_id,
			"version": parsed.version,
			"node": node.as_str(),
		}))
	}
	.await;
	Ok(access.finish(outcome).await?)
}

async fn handle_app_place(
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	input: Value,
) -> aidash_application::Result<Value> {
	let parsed: AppPlaceInput = serde_json::from_value(input)?;
	match parsed {
		AppPlaceInput::Create {
			app_id,
			scope,
			node,
			allowed_nodes,
			name,
			settings,
			viewer_restriction,
		} => match service::create_placement(
			f,
			identity,
			builtins,
			CreatePlacementRequest {
				app_id,
				scope,
				node,
				allowed_nodes,
				name,
				settings,
				viewer_restriction,
			},
		)
		.await
		{
			Ok(placement) => Ok(json!({ "ok": true, "placement": placement })),
			Err(TenantAppsError::SettingsValidation(errors)) => Ok(json!({
				"ok": false,
				"code": "INVALID_SETTINGS",
				"errors": errors,
			})),
			Err(err) => Err(map_error(err)),
		},
		AppPlaceInput::Update {
			placement_id,
			name,
			allowed_nodes,
			settings,
			viewer_restriction,
			expected_revision,
		} => match service::update_placement(
			f,
			identity,
			builtins,
			placement_id,
			UpdatePlacementRequest {
				name,
				allowed_nodes,
				settings,
				viewer_restriction,
				expected_revision,
			},
		)
		.await
		{
			Ok(placement) => Ok(json!({ "ok": true, "placement": placement })),
			Err(TenantAppsError::SettingsValidation(errors)) => Ok(json!({
				"ok": false,
				"code": "INVALID_SETTINGS",
				"errors": errors,
			})),
			Err(err) => Err(map_error(err)),
		},
		AppPlaceInput::Remove { placement_id } => {
			service::delete_placement(f, identity, placement_id)
				.await
				.map_err(map_error)?;
			Ok(json!({ "ok": true, "removed": true, "placement_id": placement_id }))
		}
	}
}
