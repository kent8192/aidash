//! Tenant Configurator tool handlers: `app_find`, `app_request`, `app_place`,
//! `app_scaffold`, `app_validate`, and `app_register` (#1658 d12, d34).
//!
//! No Configurator tool may choose, change, or roll back an app's `serving_version`.
use super::{
	builtins::{self, BuiltinAppPackage},
	listings,
	reach::AppApprovals,
	repository,
	service::{
		self, CreatePlacementRequest, MarketplacePackageBundle, TenantAppsError,
		UpdatePlacementRequest, ViewerRestrictionDto,
	},
};
use crate::{
	apps::identity::services::{access::Access, configurator::Caller},
	database::provider_io,
	federation::Federation,
};
use aidash_application::OutsideTx;
use aidash_domain::{
	apps::{AppManifest, AppSource, PlacementScopeKind},
	identity::tenant_administration::{COLLECTION, MARKETPLACE_INSTALL, NODE_READ},
	nodes::NodeName,
	registry::EntityRef,
};
use chrono::Utc;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

const MAX_MODULAR_SERVER_LINES: usize = 400;

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ScaffoldSource {
	#[default]
	Template,
	Existing,
	/// A customized app with the newer version of its original merged in.
	Upstream,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppScaffoldInput {
	#[serde(default)]
	source: ScaffoldSource,
	#[serde(default)]
	slug: Option<String>,
	#[serde(default)]
	app_id: Option<String>,
	#[serde(default)]
	name: Option<String>,
	#[serde(default)]
	description: Option<String>,
	#[serde(default)]
	version: Option<String>,
	#[serde(default)]
	from_app_id: Option<String>,
	#[serde(default)]
	from_version: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppValidateInput {
	manifest: AppManifest,
	files: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppRegisterInput {
	manifest: AppManifest,
	files: BTreeMap<String, String>,
	#[serde(default)]
	customized_from: Option<String>,
	#[serde(default)]
	request_approval_node: Option<String>,
	#[serde(default)]
	reason: Option<String>,
}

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
	/// The key of the Listing that offers the version.
	#[serde(default)]
	listing: Option<String>,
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
		return Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	};
	caller
		.during(provider_io::run_owner(provider_io::run_root(
			async |outside| perform(outside, f, &subject_identity, builtins, name, input).await,
		)))
		.await
}

/// Does the work of tool `name` for `identity`. [`execute`] first checks that
/// the caller is the Configurator.
pub(crate) async fn perform(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	name: &str,
	input: Value,
) -> aidash_application::Result<Value> {
	match name {
		"app_find" => handle_app_find(outside, f, identity, builtins, input).await,
		"app_request" => handle_app_request(outside, f, identity, builtins, input).await,
		"app_place" => handle_app_place(outside, f, identity, builtins, input).await,
		"app_scaffold" => handle_app_scaffold(outside, f, identity, builtins, input).await,
		"app_validate" => handle_app_validate(input),
		"app_register" => handle_app_register(outside, f, identity, builtins, input).await,
		other => Err(aidash_application::Error::Invalid(format!(
			"unknown Tenant App tool '{other}'"
		))),
	}
}

async fn handle_app_find(
	outside: &mut OutsideTx,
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
	let apps = service::list_tenant_apps(outside, f, identity, builtins, None)
		.await
		.map_err(map_error)?;
	let listings = if parsed.source == Some(AppSource::Builtin) {
		vec![]
	} else {
		listings::search(outside, f, identity, needle.as_deref().unwrap_or_default()).await?
	};
	let listings: Vec<Value> = listings
		.into_iter()
		.map(|listing| {
			let in_registry = apps.iter().any(|app| {
				app.versions.iter().any(|version| {
					version
						.listing
						.as_ref()
						.is_some_and(|origin| origin.key == listing.key)
				})
			});
			json!({
				"listing": listing.key,
				"app_id": listing.package_id,
				"version": listing.version,
				"name": listing.name,
				"description": listing.description,
				"author": listing.author,
				"publisher": listing.owner_tenant,
				"declared_effects": listing.permissions,
				"in_registry": in_registry,
			})
		})
		.collect();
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
				"upstream_update": app.upstream_update,
			})
		})
		.collect();
	Ok(json!({ "apps": matches, "listings": listings }))
}

async fn handle_app_request(
	outside: &mut OutsideTx,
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
	if let Some(listing) = &parsed.listing {
		take_in_once(
			outside,
			f,
			identity,
			builtins,
			listing,
			&EntityRef {
				id: parsed.app_id.clone(),
				version: parsed.version.clone(),
			},
		)
		.await?;
	}
	Ok(Access::scoped(outside, &f.store, identity, async |access| {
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
		let approvals = AppApprovals::of(access.tx.native_mut(), &tenant, &stored).await?;
		if approvals.covers(&node) {
			return Ok(json!({
				"status": "already_approved",
				"app_id": parsed.app_id,
				"version": parsed.version,
			}));
		}
		let current = crate::apps::identity::services::policies::request_review_for(
			access,
			&f.store,
			&f.config.deployment,
			&node,
			&EntityRef {
				id: parsed.app_id.clone(),
				version: parsed.version.clone(),
			},
		)
		.await?;
		if current.ready {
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
					.expr(Expr::value(current.closure_digest))
					.expr(Expr::value("open"))
					.expr(Expr::cust("NULL"))
					.expr(Expr::cust("NULL"))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(Expr::value(1_i64))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		access.tx.execute(&sql, convert_values(values)).await?;
		Ok(json!({
			"status": "requested",
			"request_id": request_id,
			"app_id": parsed.app_id,
			"version": parsed.version,
			"node": node.as_str(),
		}))
	})
	.await?)
}

/// Takes a Listing into the Registry unless its version is there already.
async fn take_in_once(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	listing: &str,
	app: &EntityRef,
) -> aidash_application::Result<()> {
	let known = Access::scoped(outside, &f.store, identity, async |access| {
		let tenant = access.identity.tenant.clone();
		repository::get_app_version(access.tx.native_mut(), &tenant, &app.id, &app.version).await
	})
	.await?;
	if known.is_some_and(|known| known.listing.is_some_and(|origin| origin.key == listing)) {
		return Ok(());
	}
	listings::take_in(outside, f, identity, builtins, listing, None, Some(app))
		.await
		.map_err(map_error)?;
	Ok(())
}

async fn handle_app_place(
	outside: &mut OutsideTx,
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
			outside,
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
			outside,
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
			service::delete_placement(outside, f, identity, placement_id)
				.await
				.map_err(map_error)?;
			Ok(json!({ "ok": true, "removed": true, "placement_id": placement_id }))
		}
	}
}

fn validate_slug(slug: &str) -> aidash_application::Result<()> {
	let bytes = slug.as_bytes();
	let ok = !bytes.is_empty()
		&& bytes.len() <= 64
		&& bytes[0].is_ascii_lowercase()
		&& bytes
			.iter()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
	if !ok {
		return Err(aidash_application::Error::Invalid(format!(
			"invalid app slug '{slug}': must start with a lowercase letter and contain only [a-z0-9-] (1..=64 chars)"
		)));
	}
	Ok(())
}

fn title_case_slug(slug: &str) -> String {
	slug.split('-')
		.filter(|part| !part.is_empty())
		.map(|part| {
			let mut chars = part.chars();
			match chars.next() {
				Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
				None => String::new(),
			}
		})
		.collect::<Vec<_>>()
		.join(" ")
}

fn replace_html_title(html: &str, title: &str) -> String {
	if let (Some(start), Some(end)) = (html.find("<title>"), html.find("</title>"))
		&& start < end
	{
		let mut out = String::with_capacity(html.len() + title.len());
		out.push_str(&html[..start + "<title>".len()]);
		out.push_str(title);
		out.push_str(&html[end..]);
		return out;
	}
	html.to_owned()
}

fn rewrite_scaffold_package(
	mut manifest: AppManifest,
	mut files: BTreeMap<String, String>,
	slug: &str,
	app_id: String,
	version: String,
	name: String,
	description: Option<String>,
) -> aidash_application::Result<(AppManifest, BTreeMap<String, String>)> {
	manifest.id = app_id;
	manifest.version = version;
	manifest.name = name.clone();
	manifest.source = AppSource::Marketplace;
	if let Some(desc) = description {
		manifest.description = desc;
	}
	if let Some(obj) = manifest.settings_schema.as_object_mut() {
		obj.insert(
			"$id".into(),
			json!(format!(
				"https://aidash.internal/apps/marketplace/{slug}/settings.schema.json"
			)),
		);
		obj.insert("title".into(), json!(format!("{name} Placement Settings")));
	}
	files.remove("README.md");
	let manifest_json = serde_json::to_string_pretty(&manifest)
		.map_err(|err| aidash_application::Error::Invalid(err.to_string()))?;
	files.insert("app.json".into(), format!("{manifest_json}\n"));
	let index_key = format!("{}/index.html", manifest.static_dir);
	if let Some(index_html) = files.get(&index_key).cloned() {
		files.insert(index_key, replace_html_title(&index_html, &name));
	}
	Ok((manifest, files))
}

fn collect_template_warnings(
	manifest: &AppManifest,
	files: &BTreeMap<String, String>,
) -> Vec<String> {
	let mut warnings = Vec::new();
	if let Some(entry_source) = files.get(&manifest.entry) {
		let lines = entry_source.lines().count();
		if lines > MAX_MODULAR_SERVER_LINES {
			warnings.push(format!(
				"{} has {lines} lines (recommended <= {MAX_MODULAR_SERVER_LINES}); split handlers, views, and GraphQL clients following apps/template/",
				manifest.entry
			));
		}
	}
	if !files.contains_key("lib/html.ts") {
		warnings.push(
			"missing lib/html.ts; prefer auto-escaping html tagged templates over manual escapeHtml() string concatenation".into(),
		);
	}
	if !files.contains_key("lib/router.ts") {
		warnings.push(
			"missing lib/router.ts; prefer URLPattern-based Router over regex if-chains".into(),
		);
	}
	if !files.keys().any(|k| k.starts_with("views/")) {
		warnings.push(
			"no views/ directory found; separate HTMX HTML builders into views/ modules".into(),
		);
	}
	if !files.keys().any(|k| k.starts_with("routes/")) {
		warnings.push(
			"no routes/ directory found; separate HTTP route handlers into routes/ modules".into(),
		);
	}
	warnings
}

async fn handle_app_scaffold(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	input: Value,
) -> aidash_application::Result<Value> {
	let parsed: AppScaffoldInput = serde_json::from_value(input)?;
	if parsed.source == ScaffoldSource::Upstream {
		return handle_upstream_merge(outside, f, identity, builtins, &parsed).await;
	}
	let slug = parsed
		.slug
		.as_deref()
		.map(str::trim)
		.unwrap_or_default()
		.to_owned();
	validate_slug(&slug)?;
	let target_id = parsed
		.app_id
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(ToOwned::to_owned)
		.unwrap_or_else(|| format!("custom.{slug}"));
	let target_version = parsed
		.version
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.unwrap_or("0.1.0")
		.to_owned();
	let target_name = parsed
		.name
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(ToOwned::to_owned)
		.unwrap_or_else(|| title_case_slug(&slug));
	let target_description = parsed
		.description
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(ToOwned::to_owned);

	match parsed.source {
		ScaffoldSource::Upstream => unreachable!("an upstream merge returned above"),
		ScaffoldSource::Template => {
			if builtins::find_builtin(builtins, &target_id).is_some() {
				return Err(aidash_application::Error::Invalid(format!(
					"app_id '{target_id}' conflicts with a built-in app; choose a custom app_id"
				)));
			}
			let template =
				builtins::load_template_package().map_err(aidash_application::Error::from)?;
			let raw_files = template
				.read_all_files()
				.map_err(aidash_application::Error::from)?;
			let description =
				target_description.or_else(|| Some(format!("{target_name} Tenant App.")));
			let (manifest, files) = rewrite_scaffold_package(
				template.manifest,
				raw_files,
				&slug,
				target_id,
				target_version,
				target_name,
				description,
			)?;
			Ok(json!({
				"source": "template",
				"customized_from": Value::Null,
				"partial_source": false,
				"manifest": manifest,
				"files": files,
				"next_steps": [
					"Write files into the Scratch Space, customize api/, domain/, views/, routes/, and static/",
					"Run `deno test` on your tests/",
					"Call `app_validate`, then `app_register` (and `app_request` if approval is not requested inline)"
				],
			}))
		}
		ScaffoldSource::Existing => {
			let from_app_id = parsed
				.from_app_id
				.as_deref()
				.map(str::trim)
				.filter(|s| !s.is_empty())
				.ok_or_else(|| {
					aidash_application::Error::Invalid(
						"from_app_id is required when source is 'existing'".into(),
					)
				})?;
			let from_version = parsed
				.from_version
				.as_deref()
				.map(str::trim)
				.filter(|s| !s.is_empty());

			if let Some(builtin) = builtins::find_builtin(builtins, from_app_id) {
				if let Some(ver) = from_version
					&& ver != builtin.manifest.version
				{
					return Err(aidash_application::Error::NotFound(format!(
						"built-in app '{from_app_id}' is at version '{}', not '{ver}'",
						builtin.manifest.version
					)));
				}
				if target_id == from_app_id
					|| builtins::find_builtin(builtins, &target_id).is_some()
				{
					return Err(aidash_application::Error::Invalid(format!(
						"cannot overwrite built-in app '{from_app_id}'; choose a derived app_id such as 'custom.{slug}'"
					)));
				}
				let base_version = builtin.manifest.version.clone();
				let raw_files = builtin
					.read_all_files()
					.map_err(aidash_application::Error::from)?;
				let (manifest, files) = rewrite_scaffold_package(
					builtin.manifest.clone(),
					raw_files,
					&slug,
					target_id,
					target_version,
					target_name,
					target_description,
				)?;
				let customized_from = format!("{from_app_id}@{base_version}");
				return Ok(json!({
					"source": "existing",
					"customized_from": customized_from,
					"partial_source": false,
					"manifest": manifest,
					"files": files,
					"next_steps": [
						"Apply focused customizations in the Scratch Space while keeping Record schemas merge-patch compatible",
						"Run `deno test` to verify customized behavior",
						"Call `app_validate`, then `app_register` with `customized_from` set"
					],
				}));
			}

			if builtins::find_builtin(builtins, &target_id).is_some() {
				return Err(aidash_application::Error::Invalid(format!(
					"app_id '{target_id}' conflicts with a built-in app; choose a custom app_id"
				)));
			}

			let stored = Access::scoped(outside, &f.store, identity, async |access| {
				let tenant = access.identity.tenant.clone();
				if let Some(ver) = from_version {
					repository::get_app_version(access.tx.native_mut(), &tenant, from_app_id, ver)
						.await
				} else {
					let versions =
						repository::list_app_versions(access.tx.native_mut(), &tenant, from_app_id)
							.await?;
					Ok(listings::newest(&versions).cloned())
				}
			})
			.await?
			.ok_or_else(|| {
				aidash_application::Error::NotFound(format!(
					"app '{from_app_id}' was not found in built-in apps or the Tenant Registry"
				))
			})?;
			// A new version of the same app may start from a withdrawn one.
			if target_id != from_app_id {
				listings::require_original(&stored).map_err(map_error)?;
			}
			if stored.listing.is_some() && target_id == from_app_id {
				return Err(aidash_application::Error::Invalid(format!(
					"'{from_app_id}' came from the Marketplace; choose a derived app_id such as 'custom.{slug}'"
				)));
			}
			let base_version = stored.manifest.version.clone();
			if target_id == from_app_id && target_version == base_version {
				return Err(aidash_application::Error::Invalid(format!(
					"bump version (currently '{base_version}') or choose a new app_id when customizing '{from_app_id}'"
				)));
			}

			let (raw_files, partial_source) = if !stored.package_files.is_empty() {
				(stored.package_files, false)
			} else {
				let mut reconstructed = BTreeMap::new();
				let static_prefix = format!("{}/", stored.manifest.static_dir);
				for (rel, b64) in &stored.static_assets_b64 {
					reconstructed.insert(format!("{static_prefix}{rel}"), format!("base64:{b64}"));
				}
				for (entry, src) in &stored.bundled_tool_sources {
					reconstructed.insert(entry.clone(), src.clone());
				}
				(reconstructed, true)
			};

			let (manifest, files) = rewrite_scaffold_package(
				stored.manifest,
				raw_files,
				&slug,
				target_id,
				target_version,
				target_name,
				target_description,
			)?;
			let customized_from = format!("{from_app_id}@{base_version}");
			Ok(json!({
				"source": "existing",
				"customized_from": customized_from,
				"partial_source": partial_source,
				"manifest": manifest,
				"files": files,
				"next_steps": [
					"Apply focused customizations in the Scratch Space and add/update tests",
					"Call `app_validate`, then `app_register` with `customized_from` set"
				],
			}))
		}
	}
}

async fn handle_upstream_merge(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	parsed: &AppScaffoldInput,
) -> aidash_application::Result<Value> {
	let app_id = parsed
		.app_id
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.ok_or_else(|| {
			aidash_application::Error::Invalid(
				"app_id names the customized app when source is 'upstream'".into(),
			)
		})?;
	let merged = listings::merge(
		outside,
		f,
		identity,
		builtins,
		app_id,
		parsed
			.version
			.as_deref()
			.map(str::trim)
			.filter(|s| !s.is_empty()),
	)
	.await
	.map_err(map_error)?;
	Ok(json!({
		"source": "upstream",
		"customized_from": merged.customized_from,
		"manifest": merged.manifest,
		"files": merged.files,
		"taken": merged.taken,
		"conflicts": merged.conflicts,
		"next_steps": [
			"Settle every conflict: `files` keeps the customized side, and each conflict shows the original before and after",
			"Compare `app.json` in the conflicts and carry over new settings, Declared Effects and bundled tools the app needs",
			"Run `deno test`, call `app_validate`, then `app_register` with this `customized_from`"
		],
	}))
}

fn handle_app_validate(input: Value) -> aidash_application::Result<Value> {
	let parsed: AppValidateInput = serde_json::from_value(input)?;
	let allowlist = builtins::default_cdn_allowlist();
	let warnings = collect_template_warnings(&parsed.manifest, &parsed.files);
	match service::check_package(
		&parsed.manifest,
		&parsed.files,
		&allowlist,
		parsed.manifest.source,
	) {
		Ok(validated) => Ok(json!({
			"ok": true,
			"app_id": validated.manifest.id,
			"version": validated.manifest.version,
			"manifest_digest": validated.manifest_digest,
			"effective_effects": validated
				.effective_effects
				.iter()
				.map(ToString::to_string)
				.collect::<Vec<_>>(),
			"file_count": validated.files.len(),
			"errors": [],
			"warnings": warnings,
		})),
		Err(err) => Ok(json!({
			"ok": false,
			"errors": err
				.to_string()
				.split("; ")
				.map(str::trim)
				.filter(|s| !s.is_empty())
				.collect::<Vec<_>>(),
			"warnings": warnings,
		})),
	}
}

async fn handle_app_register(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &crate::authorization::identity::SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	input: Value,
) -> aidash_application::Result<Value> {
	let mut parsed: AppRegisterInput = serde_json::from_value(input)?;
	if builtins::find_builtin(builtins, &parsed.manifest.id).is_some() {
		return Err(aidash_application::Error::Invalid(format!(
			"cannot register or overwrite built-in app '{}'; use a custom app_id",
			parsed.manifest.id
		)));
	}
	// Configurator-registered apps always enter the Marketplace/approval lifecycle
	// and never auto-approve or modify serving_version.
	parsed.manifest.source = AppSource::Marketplace;
	if !parsed.files.contains_key("app.json") {
		let manifest_json = serde_json::to_string_pretty(&parsed.manifest)
			.map_err(|err| aidash_application::Error::Invalid(err.to_string()))?;
		parsed
			.files
			.insert("app.json".into(), format!("{manifest_json}\n"));
	}
	let warnings = collect_template_warnings(&parsed.manifest, &parsed.files);
	let app_id = parsed.manifest.id.clone();
	let version = parsed.manifest.version.clone();
	let allowlist = builtins::default_cdn_allowlist();
	let summary = service::install_marketplace_package(
		outside,
		f,
		identity,
		builtins,
		&allowlist,
		MarketplacePackageBundle {
			manifest: parsed.manifest,
			files: parsed.files,
			customized_from: parsed.customized_from,
		},
	)
	.await
	.map_err(map_error)?;

	let approval_request = if let Some(node) = parsed
		.request_approval_node
		.as_deref()
		.map(str::trim)
		.filter(|s| !s.is_empty())
	{
		Some(
			handle_app_request(
				outside,
				f,
				identity,
				builtins,
				json!({
					"app_id": app_id,
					"version": version,
					"node": node,
					"reason": parsed.reason,
				}),
			)
			.await?,
		)
	} else {
		None
	};

	Ok(json!({
		"ok": true,
		"app": summary,
		"approval_request": approval_request,
		"warnings": warnings,
		"serving_version_unchanged": true,
	}))
}
