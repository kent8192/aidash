//! Persistence adapter for Tenant Apps, App Placements, audit history, pins,
//! recent opens, per-Placement Preview origins, and Registry app/bundled-tool rows (#1658).
use super::models::{
	AppPinRow, AppPlacementChangeRow, AppPlacementRow, AppRecentOpenRow, AppServingVersionRow,
};
use crate::apps::execution::capabilities::models::CorePreviews;
use crate::apps::registry::models::{Definition, states::DefinitionKind};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{
	apps::{
		AppManifest, AppSource, ChosenAgents, ListingOrigin, PlacementScopeKind, PlacementSpec,
		REGISTRY_KIND, ViewerAccess,
	},
	nodes::NodeName,
	preview::{APP_KIND, PreviewLabel},
	registry::{EntityRef, Entry},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Json, Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden as _, IntoValue, OnConflict, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder, SimpleExpr,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// A Serving Version that has not run since it was chosen.
pub const STARTING: &str = "starting";

const PREVIEW_SCOPE: DeploymentScopeReason = DeploymentScopeReason::PreviewGateway;

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

fn source_str(source: AppSource) -> &'static str {
	match source {
		AppSource::Builtin => "builtin",
		AppSource::Marketplace => "marketplace",
	}
}

fn parse_source(raw: &str) -> Result<AppSource> {
	match raw {
		"builtin" => Ok(AppSource::Builtin),
		"marketplace" => Ok(AppSource::Marketplace),
		other => Err(Error::Invalid(format!("unknown app source '{other}'"))),
	}
}

fn scope_str(scope: PlacementScopeKind) -> &'static str {
	match scope {
		PlacementScopeKind::Node => "node",
		PlacementScopeKind::Tenant => "tenant",
	}
}

fn parse_scope(raw: &str) -> Result<PlacementScopeKind> {
	match raw {
		"node" => Ok(PlacementScopeKind::Node),
		"tenant" => Ok(PlacementScopeKind::Tenant),
		other => Err(Error::Invalid(format!("unknown placement scope '{other}'"))),
	}
}

/// Persisted metadata payload stored inside `registry.metadata` for `kind = 'app'`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredAppVersion {
	pub version_id: Uuid,
	pub source: AppSource,
	pub manifest: AppManifest,
	pub approved: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub approved_at: Option<DateTime<Utc>>,
	/// The Agents the approver chose for the places the manifest leaves open.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub chosen_agents: ChosenAgents,
	#[serde(default)]
	pub withdrawn: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub withdrawn_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub withdrawn_reason: Option<String>,
	#[serde(default)]
	pub viewer_access: ViewerAccess,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allowed_nodes: Option<BTreeSet<NodeName>>,
	#[serde(default)]
	pub package_ref: String,
	#[serde(default)]
	pub manifest_digest: String,
	/// Optional map of `static/` relative path -> raw bytes (base64 encoded) for Marketplace installs.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub static_assets_b64: BTreeMap<String, String>,
	/// Pending bundled Script tool source files registered only after Catalog Approval (#1658 d25, d36).
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub bundled_tool_sources: BTreeMap<String, String>,
	/// Full package file map (relative path -> UTF-8 source or `base64:...`) preserved for customization and auditing.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub package_files: BTreeMap<String, String>,
	/// Optional `<app_id>@<version>` lineage recorded when forked/customized from an existing app.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub customized_from: Option<String>,
	/// The original's files when the Registry does not keep them: a release
	/// replaces a built-in app, and merging a newer original needs both
	/// (#1658 d42).
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub base_files: BTreeMap<String, String>,
	/// The Marketplace Listing this version was taken from.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub listing: Option<ListingOrigin>,
	pub created_at: DateTime<Utc>,
}

impl StoredAppVersion {
	/// The Registry definition of this version. Catalog approval and the
	/// Registry's lists read every kind as an [`Entry`].
	fn to_metadata(&self) -> Result<Value> {
		let manifest = &self.manifest;
		Ok(serde_json::to_value(Entry {
			binding_normalization: None,
			installation: None,
			id: manifest.id.clone(),
			version: manifest.version.clone(),
			kind: REGISTRY_KIND.into(),
			name: [("en".into(), manifest.name.clone())].into(),
			description: [("en".into(), manifest.description.clone())].into(),
			capabilities: vec![],
			tags: vec![],
			languages: vec![],
			schema: manifest.settings_schema.clone(),
			config: serde_json::to_value(self)?,
		})?)
	}

	fn from_metadata(metadata: Value) -> Result<Self> {
		serde_json::from_value::<Entry>(metadata)
			.and_then(|entry| serde_json::from_value(entry.config))
			.map_err(|error| Error::Invalid(format!("invalid app registry metadata: {error}")))
	}
}

/// Active Serving Version row decoded from `app_serving_versions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServingVersionRecord {
	pub tenant: String,
	pub app_id: String,
	pub source: AppSource,
	pub version_id: Option<Uuid>,
	pub version: Option<String>,
	pub previous_version: Option<String>,
	pub selected_by: Option<String>,
	pub selected_at: Option<DateTime<Utc>>,
	pub withdrawn_reason: Option<String>,
	pub withdrawn_at: Option<DateTime<Utc>>,
	pub always_on: bool,
	pub pod_status: String,
	pub updated_at: DateTime<Utc>,
}

impl ServingVersionRecord {
	/// The version that answers until this one has run once. A version keeps
	/// `starting` in its row until then, whichever process sees it run.
	pub fn answering_meanwhile(&self) -> Option<&str> {
		(self.pod_status == STARTING)
			.then_some(self.previous_version.as_deref())
			.flatten()
	}

	/// The version to go back to when `next` replaces this one: the last that
	/// ran, not a replacement that never did.
	pub fn last_run_before(&self, next: &str) -> Option<String> {
		self.answering_meanwhile()
			.or(self.version.as_deref())
			.filter(|version| *version != next)
			.map(str::to_owned)
	}
}

/// Stored App Placement decoded with its stable Preview origin label when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlacement {
	pub spec: PlacementSpec,
	pub source: AppSource,
	pub revision: i64,
	pub created_by: String,
	pub created_at: DateTime<Utc>,
	pub updated_by: String,
	pub updated_at: DateTime<Utc>,
}

/// Append-only audit row from `app_placement_changes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlacementChange {
	pub id: Uuid,
	pub placement_id: Uuid,
	pub app_id: String,
	pub action: String,
	pub actor: String,
	pub changed_at: DateTime<Utc>,
	pub summary: String,
	pub settings_changed: bool,
	pub restriction_changed: bool,
	pub before_spec: Option<Value>,
	pub after_spec: Option<Value>,
}

/// Recent open entry used for 7-day pre-warming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentOpenRecord {
	pub placement_id: Uuid,
	pub app_id: String,
	pub last_opened_at: DateTime<Utc>,
}

/// Preview gateway lookup result for a `core_previews` row of `kind = 'app'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPreviewRecord {
	pub preview_id: Uuid,
	pub tenant: String,
	pub placement_id: Uuid,
	pub label: PreviewLabel,
}

/// Active viewing session record for a Tenant App origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPreviewSession {
	pub id: Uuid,
	pub subject: String,
	pub credential_id: Uuid,
	pub origin: String,
	pub expires_at: DateTime<Utc>,
}

struct PreviewAppRow {
	id: Uuid,
	tenant: String,
	placement_id: Option<Uuid>,
	label: String,
}
crate::native_record!(PreviewAppRow {
	id,
	tenant,
	placement_id,
	label
});

struct PreviewSessionRaw {
	id: Uuid,
	subject: String,
	credential_id: Uuid,
	origin: String,
	expires_at: DateTime<Utc>,
}
crate::native_record!(PreviewSessionRaw {
	id,
	subject,
	credential_id,
	origin,
	expires_at
});

fn decode_allowed_nodes(value: Option<Value>) -> Result<Option<BTreeSet<NodeName>>> {
	let Some(value) = value else {
		return Ok(None);
	};
	if value.is_null() {
		return Ok(None);
	}
	let arr = value
		.as_array()
		.ok_or_else(|| Error::Invalid("allowed_nodes must be a JSON array".into()))?;
	let mut set = BTreeSet::new();
	for item in arr {
		let raw = item
			.as_str()
			.ok_or_else(|| Error::Invalid("allowed_nodes entry must be a string".into()))?;
		set.insert(NodeName::parse(raw)?);
	}
	Ok(Some(set))
}

fn encode_allowed_nodes(nodes: Option<&BTreeSet<NodeName>>) -> Value {
	match nodes {
		None => Value::Null,
		Some(set) => Value::Array(
			set.iter()
				.map(|node| Value::String(node.as_str().to_owned()))
				.collect(),
		),
	}
}

fn decode_viewer_access(value: Option<Value>) -> Result<ViewerAccess> {
	let Some(value) = value else {
		return Ok(ViewerAccess::AllMembers);
	};
	if value.is_null() {
		return Ok(ViewerAccess::AllMembers);
	}
	serde_json::from_value(value)
		.map_err(|error| Error::Invalid(format!("stored viewer_restriction is invalid: {error}")))
}

fn encode_viewer_access(access: &ViewerAccess) -> Option<Value> {
	match access {
		ViewerAccess::AllMembers => None,
		restricted @ ViewerAccess::Restricted { .. } => Some(
			serde_json::to_value(restricted).expect("ViewerAccess::Restricted serializes cleanly"),
		),
	}
}

fn placement_from_row(row: AppPlacementRow) -> Result<StoredPlacement> {
	let scope = parse_scope(&row.scope)?;
	let source = parse_source(&row.source)?;
	let node = row.node.as_deref().map(NodeName::parse).transpose()?;
	let allowed_nodes = decode_allowed_nodes(row.allowed_nodes.map(|v| v.0))?;
	let viewer_access = decode_viewer_access(row.viewer_restriction.map(|v| v.0))?;
	let spec = PlacementSpec {
		id: row.id,
		tenant: row.tenant,
		app_id: row.app_id,
		scope,
		node,
		name: row.name,
		pinned: false,
		always_on: false,
		settings: row.settings.0,
		viewer_access,
		allowed_nodes,
	};
	Ok(StoredPlacement {
		spec,
		source,
		revision: row.revision,
		created_by: row.created_by,
		created_at: row.created_at,
		updated_by: row.updated_by,
		updated_at: row.updated_at,
	})
}

fn placement_to_row(placement: &StoredPlacement) -> AppPlacementRow {
	let allowed_nodes = placement
		.spec
		.allowed_nodes
		.as_ref()
		.map(|set| Json(encode_allowed_nodes(Some(set))));
	let viewer_restriction = encode_viewer_access(&placement.spec.viewer_access).map(Json);
	AppPlacementRow {
		id: placement.spec.id,
		tenant: placement.spec.tenant.clone(),
		app_id: placement.spec.app_id.clone(),
		source: source_str(placement.source).to_owned(),
		scope: scope_str(placement.spec.scope).to_owned(),
		node: placement.spec.node.as_ref().map(|n| n.as_str().to_owned()),
		allowed_nodes,
		name: placement.spec.name.clone(),
		settings: Json(placement.spec.settings.clone()),
		viewer_restriction,
		revision: placement.revision,
		created_by: placement.created_by.clone(),
		created_at: placement.created_at,
		updated_by: placement.updated_by.clone(),
		updated_at: placement.updated_at,
	}
}

fn serving_from_row(row: AppServingVersionRow) -> Result<ServingVersionRecord> {
	Ok(ServingVersionRecord {
		tenant: row.tenant,
		app_id: row.app_id,
		source: parse_source(&row.source)?,
		version_id: row.version_id,
		version: row.version,
		previous_version: row.previous_version,
		selected_by: row.selected_by,
		selected_at: row.selected_at,
		withdrawn_reason: row.withdrawn_reason,
		withdrawn_at: row.withdrawn_at,
		always_on: row.always_on,
		pod_status: row.pod_status,
		updated_at: row.updated_at,
	})
}

/// Loads the live Placement `settings` JSON object for the App API GraphQL
/// `placementSettings` resolver (#1658 d37).
pub async fn load_live_placement_settings(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
) -> Result<Value> {
	let row = AppPlacementRow::objects()
		.filter(AppPlacementRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppPlacementRow::field_id().eq(placement_id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
	if !row.settings.0.is_object() {
		return Err(Error::Invalid(
			"stored placement settings must be a JSON object".into(),
		));
	}
	Ok(row.settings.0)
}

pub async fn get_serving_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	app_id: &str,
) -> Result<Option<ServingVersionRecord>> {
	AppServingVersionRow::objects()
		.filter(AppServingVersionRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppServingVersionRow::field_app_id().eq(app_id.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(serving_from_row)
		.transpose()
}

/// Notes that the chosen version runs, which ends the time its predecessor
/// answers for it.
pub async fn settle_serving_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	app_id: &str,
	version: &str,
) -> Result<()> {
	// orm-query-exception: one guarded UPDATE cannot settle a version chosen since
	let (sql, values) = Query::update()
		.table(Alias::new(AppServingVersionRow::table_name()))
		.value(Alias::new("pod_status"), "running")
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
		.and_where(Expr::col(Alias::new("app_id")).eq(Expr::value(app_id)))
		.and_where(Expr::col(Alias::new("version")).eq(Expr::value(version)))
		.and_where(Expr::col(Alias::new("pod_status")).eq(Expr::value(STARTING)))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

pub async fn list_serving_versions(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Vec<ServingVersionRecord>> {
	let rows = AppServingVersionRow::objects()
		.filter(AppServingVersionRow::field_tenant().eq(tenant.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	rows.into_iter().map(serving_from_row).collect()
}

/// Orders everything that changes which versions of an app exist, serve or are
/// tried. Each of them decides on rows it read before, so it takes this lock
/// first and holds it until it commits.
pub(crate) async fn lock_app(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	app_id: &str,
) -> Result<()> {
	let (key, args) = app_lock(tenant, app_id);
	lock_order::advisory_xact(tx, LockResource::AdvisoryTenantApp, key, args).await
}

/// [`lock_app`] for apps of any Tenant, in the one order every caller uses.
/// `late` is for a transaction that may hold later locks already: it is refused
/// instead of waiting then.
pub(crate) async fn lock_apps(
	tx: &mut dyn TransactionExecutor,
	apps: impl IntoIterator<Item = (String, String)>,
	late: bool,
) -> Result<()> {
	let mut locks: Vec<_> = apps
		.into_iter()
		.map(|(tenant, app_id)| app_lock(&tenant, &app_id))
		.collect();
	locks.sort_by(|left, right| left.0.cmp(&right.0));
	locks.dedup_by(|left, right| left.0 == right.0);
	for (key, args) in locks {
		let resource = LockResource::AdvisoryTenantApp;
		if late {
			lock_order::queries::advisory_xact_late(&mut *tx, resource, key, args).await?;
		} else {
			lock_order::advisory_xact(&mut *tx, resource, key, args).await?;
		}
	}
	Ok(())
}

fn app_lock(tenant: &str, app_id: &str) -> (LockKey, Vec<SimpleExpr>) {
	let key = format!("tenant-app:{tenant}:{app_id}");
	let args = vec![SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![Expr::value(key.clone()).into(), Expr::value(0_i64).into()],
	)];
	(LockKey::Text(key), args)
}

pub async fn upsert_serving_version(
	tx: &mut dyn TransactionExecutor,
	record: &ServingVersionRecord,
) -> Result<()> {
	let version_id_expr = match record.version_id {
		Some(id) => Expr::value(id),
		None => Expr::cust("NULL"),
	};
	let version_expr = match &record.version {
		Some(v) => Expr::value(v.clone()),
		None => Expr::cust("NULL"),
	};
	let previous_expr = match &record.previous_version {
		Some(v) => Expr::value(v.clone()),
		None => Expr::cust("NULL"),
	};
	let selected_by_expr = match &record.selected_by {
		Some(v) => Expr::value(v.clone()),
		None => Expr::cust("NULL"),
	};
	let selected_at_expr = match record.selected_at {
		Some(v) => Expr::value(v),
		None => Expr::cust("NULL"),
	};
	let withdrawn_reason_expr = match &record.withdrawn_reason {
		Some(v) => Expr::value(v.clone()),
		None => Expr::cust("NULL"),
	};
	let withdrawn_at_expr = match record.withdrawn_at {
		Some(v) => Expr::value(v),
		None => Expr::cust("NULL"),
	};
	let (sql, values) = Query::insert()
		.into_table(Alias::new(AppServingVersionRow::table_name()))
		.columns(
			[
				"tenant",
				"app_id",
				"source",
				"version_id",
				"version",
				"previous_version",
				"selected_by",
				"selected_at",
				"withdrawn_reason",
				"withdrawn_at",
				"always_on",
				"pod_status",
				"updated_at",
			]
			.map(Alias::new),
		)
		.from_subquery(
			Query::select()
				.expr(Expr::value(record.tenant.clone()))
				.expr(Expr::value(record.app_id.clone()))
				.expr(Expr::value(source_str(record.source)))
				.expr(version_id_expr)
				.expr(version_expr)
				.expr(previous_expr)
				.expr(selected_by_expr)
				.expr(selected_at_expr)
				.expr(withdrawn_reason_expr)
				.expr(withdrawn_at_expr)
				.expr(Expr::value(record.always_on))
				.expr(Expr::value(record.pod_status.clone()))
				.expr(Expr::value(record.updated_at))
				.to_owned(),
		)
		.on_conflict(
			OnConflict::columns(["tenant", "app_id"].map(Alias::new))
				.update_columns(
					[
						"source",
						"version_id",
						"version",
						"previous_version",
						"selected_by",
						"selected_at",
						"withdrawn_reason",
						"withdrawn_at",
						"always_on",
						"pod_status",
						"updated_at",
					]
					.map(Alias::new),
				)
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

pub async fn get_placement(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
) -> Result<Option<StoredPlacement>> {
	AppPlacementRow::objects()
		.filter(AppPlacementRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppPlacementRow::field_id().eq(placement_id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(placement_from_row)
		.transpose()
}

pub async fn get_placement_shared(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
) -> Result<Option<StoredPlacement>> {
	let held = lock_order::late::query_optional(
		&mut *tx,
		LockResource::AppPlacements,
		vec![LockKey::Uuid(placement_id)],
		LockMode::Share,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.column("id")
			.from("app_placements")
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(placement_id)))
			.to_owned(),
	)
	.await?;
	if held.is_none() {
		return Ok(None);
	}
	get_placement(tx, tenant, placement_id).await
}

pub async fn get_placement_for_update(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
) -> Result<Option<StoredPlacement>> {
	let held = lock_order::late::query_optional(
		&mut *tx,
		LockResource::AppPlacements,
		vec![LockKey::Uuid(placement_id)],
		LockMode::Update,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.column("id")
			.from("app_placements")
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(placement_id)))
			.to_owned(),
	)
	.await?;
	if held.is_none() {
		return Ok(None);
	}
	get_placement(tx, tenant, placement_id).await
}

pub async fn list_placements_for_tenant(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Vec<StoredPlacement>> {
	let rows = AppPlacementRow::objects()
		.filter(AppPlacementRow::field_tenant().eq(tenant.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	rows.into_iter().map(placement_from_row).collect()
}

pub async fn insert_placement(
	tx: &mut dyn TransactionExecutor,
	placement: &StoredPlacement,
) -> Result<()> {
	let row = placement_to_row(placement);
	AppPlacementRow::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Inserts a Tenant-wide Placement unless one with its id exists. Returns
/// whether it was inserted.
pub(super) async fn insert_placement_if_absent(
	tx: &mut dyn TransactionExecutor,
	placement: &StoredPlacement,
) -> Result<bool> {
	let row = placement_to_row(placement);
	let (sql, values) = Query::insert()
		.into_table(Alias::new(AppPlacementRow::table_name()))
		.columns(
			[
				"id",
				"tenant",
				"app_id",
				"source",
				"scope",
				"name",
				"settings",
				"revision",
				"created_by",
				"created_at",
				"updated_by",
				"updated_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(row.id),
			IntoValue::into_value(row.tenant),
			IntoValue::into_value(row.app_id),
			IntoValue::into_value(row.source),
			IntoValue::into_value(row.scope),
			IntoValue::into_value(row.name),
			IntoValue::into_value(row.settings.0),
			IntoValue::into_value(row.revision),
			IntoValue::into_value(row.created_by),
			IntoValue::into_value(row.created_at),
			IntoValue::into_value(row.updated_by),
			IntoValue::into_value(row.updated_at),
		])
		.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
		.build(PostgresQueryBuilder);
	Ok(tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?
		.rows_affected
		== 1)
}

pub async fn update_placement(
	tx: &mut dyn TransactionExecutor,
	placement: &StoredPlacement,
) -> Result<()> {
	let row = placement_to_row(placement);
	AppPlacementRow::objects()
		.save_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

pub async fn delete_placement(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
) -> Result<bool> {
	let (sql, values) = AppPlacementRow::objects()
		.filter(AppPlacementRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppPlacementRow::field_id().eq(placement_id))
		.delete_query()
		.map_err(framework)?
		.build(PostgresQueryBuilder);
	let deleted = tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?
		.rows_affected;
	Ok(deleted == 1)
}

pub async fn insert_placement_change(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	change: &StoredPlacementChange,
) -> Result<()> {
	let row = AppPlacementChangeRow {
		id: change.id,
		tenant: tenant.to_owned(),
		placement_id: change.placement_id,
		app_id: change.app_id.clone(),
		action: change.action.clone(),
		actor: change.actor.clone(),
		changed_at: change.changed_at,
		summary: change.summary.clone(),
		settings_changed: change.settings_changed,
		restriction_changed: change.restriction_changed,
		before_spec: change.before_spec.clone().map(Json),
		after_spec: change.after_spec.clone().map(Json),
	};
	AppPlacementChangeRow::objects()
		.insert_with_executor(tx, &row)
		.await
		.map_err(framework)?;
	Ok(())
}

pub async fn list_placement_changes(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
) -> Result<Vec<StoredPlacementChange>> {
	let mut rows = AppPlacementChangeRow::objects()
		.filter(AppPlacementChangeRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppPlacementChangeRow::field_placement_id().eq(placement_id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	rows.sort_by_key(|right| std::cmp::Reverse(right.changed_at));
	Ok(rows
		.into_iter()
		.map(|row| StoredPlacementChange {
			id: row.id,
			placement_id: row.placement_id,
			app_id: row.app_id,
			action: row.action,
			actor: row.actor,
			changed_at: row.changed_at,
			summary: row.summary,
			settings_changed: row.settings_changed,
			restriction_changed: row.restriction_changed,
			before_spec: row.before_spec.map(|v| v.0),
			after_spec: row.after_spec.map(|v| v.0),
		})
		.collect())
}

pub async fn set_pin(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	placement_id: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new(AppPinRow::table_name()))
		.columns(["tenant", "subject", "placement_id", "pinned_at"].map(Alias::new))
		.values_panic([
			IntoValue::into_value(tenant.to_owned()),
			IntoValue::into_value(subject.to_owned()),
			IntoValue::into_value(placement_id),
			IntoValue::into_value(now),
		])
		.on_conflict(
			OnConflict::columns(["tenant", "subject", "placement_id"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

pub async fn clear_pin(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	placement_id: Uuid,
) -> Result<()> {
	let (sql, values) = AppPinRow::objects()
		.filter(AppPinRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppPinRow::field_subject().eq(subject.to_owned()))
		.filter(AppPinRow::field_placement_id().eq(placement_id))
		.delete_query()
		.map_err(framework)?
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

pub async fn list_pinned_ids(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> Result<BTreeSet<Uuid>> {
	let rows = AppPinRow::objects()
		.filter(AppPinRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppPinRow::field_subject().eq(subject.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	Ok(rows.into_iter().map(|row| row.placement_id).collect())
}

pub async fn record_recent_open(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	placement_id: Uuid,
	app_id: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new(AppRecentOpenRow::table_name()))
		.columns(
			[
				"tenant",
				"subject",
				"placement_id",
				"app_id",
				"last_opened_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(tenant.to_owned()),
			IntoValue::into_value(subject.to_owned()),
			IntoValue::into_value(placement_id),
			IntoValue::into_value(app_id.to_owned()),
			IntoValue::into_value(now),
		])
		.on_conflict(
			OnConflict::columns(["tenant", "subject", "placement_id"].map(Alias::new))
				.update_columns(["app_id", "last_opened_at"].map(Alias::new))
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

pub async fn list_last_opened_map(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
) -> Result<BTreeMap<Uuid, DateTime<Utc>>> {
	let rows = AppRecentOpenRow::objects()
		.filter(AppRecentOpenRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppRecentOpenRow::field_subject().eq(subject.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	Ok(rows
		.into_iter()
		.map(|row| (row.placement_id, row.last_opened_at))
		.collect())
}

/// Lists Placements opened by `subject` at or after `since` (used for 7-day pre-warming).
pub async fn list_recent_opens_since(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	since: DateTime<Utc>,
) -> Result<Vec<RecentOpenRecord>> {
	let mut items: Vec<RecentOpenRecord> = AppRecentOpenRow::objects()
		.filter(AppRecentOpenRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppRecentOpenRow::field_subject().eq(subject.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.filter(|row| row.last_opened_at >= since)
		.map(|row| RecentOpenRecord {
			placement_id: row.placement_id,
			app_id: row.app_id,
			last_opened_at: row.last_opened_at,
		})
		.collect();
	items.sort_by_key(|right| std::cmp::Reverse(right.last_opened_at));
	Ok(items)
}

/// Fetches the existing stable Preview label for a Tenant App Placement, if any.
pub async fn get_app_preview_label(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
) -> Result<Option<(Uuid, PreviewLabel)>> {
	let row = CorePreviews::objects()
		.filter(CorePreviews::field_tenant().eq(tenant.to_owned()))
		.filter(CorePreviews::field_kind().eq(APP_KIND.to_owned()))
		.filter(CorePreviews::field_placement_id().eq(Some(placement_id)))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop();
	match row {
		Some(row) => Ok(Some((row.id, PreviewLabel::parse(row.label)?))),
		None => Ok(None),
	}
}

/// Allocates or returns the stable `core_previews` origin row for `(tenant, placement_id)`.
pub async fn ensure_app_preview_origin(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	placement_id: Uuid,
	created_by: &str,
) -> Result<(Uuid, PreviewLabel)> {
	if let Some(existing) = get_app_preview_label(&mut *tx, tenant, placement_id).await? {
		return Ok(existing);
	}
	for _ in 0..4 {
		let preview_id = Uuid::new_v4();
		let label = PreviewLabel::generate()?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new("core_previews"))
			.columns(
				[
					"id",
					"tenant",
					"kind",
					"placement_id",
					"label",
					"created_by",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(preview_id),
				IntoValue::into_value(tenant.to_owned()),
				IntoValue::into_value(APP_KIND),
				IntoValue::into_value(placement_id),
				IntoValue::into_value(label.as_str().to_owned()),
				IntoValue::into_value(created_by.to_owned()),
			])
			.on_conflict(
				OnConflict::column(Alias::new("label"))
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(framework)?
			.rows_affected
			== 1
		{
			return Ok((preview_id, label));
		}
		if let Some(existing) = get_app_preview_label(&mut *tx, tenant, placement_id).await? {
			return Ok(existing);
		}
	}
	Err(Error::Internal(
		"app preview label could not be allocated".into(),
	))
}

/// Fetches the `preview_id -> PreviewLabel` map for all `kind = 'app'` origins of a Tenant.
pub async fn list_app_preview_labels(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
) -> Result<BTreeMap<Uuid, PreviewLabel>> {
	let rows = CorePreviews::objects()
		.filter(CorePreviews::field_tenant().eq(tenant.to_owned()))
		.filter(CorePreviews::field_kind().eq(APP_KIND.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	let mut map = BTreeMap::new();
	for row in rows {
		if let Some(placement_id) = row.placement_id {
			map.insert(placement_id, PreviewLabel::parse(row.label)?);
		}
	}
	Ok(map)
}

/// Resolves a random subdomain label to its Tenant App Placement preview row under
/// Deployment Scope. Returns `Ok(None)` for unknown or non-app hosts.
pub async fn resolve_app_preview_by_label(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	label: &PreviewLabel,
) -> Result<Option<AppPreviewRecord>> {
	// orm-query-exception: a scoped pool, which takes no ORM query, runs it
	let query = Query::select()
		.columns([
			Alias::new("id"),
			Alias::new("tenant"),
			Alias::new("placement_id"),
			Alias::new("label"),
		])
		.from(Alias::new("core_previews"))
		.and_where(Expr::col(Alias::new("kind")).eq(Expr::value(APP_KIND)))
		.and_where(Expr::col(Alias::new("label")).eq(Expr::value(label.as_str())))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	let row: Option<PreviewAppRow> = crate::database::native::query_as(&query)
		.columns(&["id", "tenant", "placement_id", "label"])
		.fetch_optional(pool.in_scope_with(outside, &TenancyScope::Deployment(PREVIEW_SCOPE)))
		.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let Some(placement_id) = row.placement_id else {
		return Ok(None);
	};
	Ok(Some(AppPreviewRecord {
		preview_id: row.id,
		tenant: row.tenant,
		placement_id,
		label: PreviewLabel::parse(row.label)?,
	}))
}

/// Records a single-use ticket digest in `core_preview_tickets` for a Tenant App origin.
#[allow(clippy::too_many_arguments)]
pub async fn insert_app_preview_ticket(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	preview_id: Uuid,
	subject: &str,
	credential_id: Uuid,
	origin: &str,
	digest: &str,
	expires_at: DateTime<Utc>,
) -> Result<()> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new("core_preview_tickets"))
		.columns(
			[
				"id",
				"tenant",
				"preview_id",
				"subject",
				"credential_id",
				"peer_sender",
				"peer_receiver",
				"peer_subject",
				"peer_run_id",
				"origin",
				"digest",
				"expires_at",
			]
			.map(Alias::new),
		)
		.from_subquery(
			Query::select()
				.expr(Expr::value(Uuid::new_v4()))
				.expr(Expr::value(tenant.to_owned()))
				.expr(Expr::value(preview_id))
				.expr(Expr::value(subject.to_owned()))
				.expr(Expr::value(credential_id))
				.expr(Expr::cust("NULL"))
				.expr(Expr::cust("NULL"))
				.expr(Expr::cust("NULL"))
				.expr(Expr::cust("NULL"))
				.expr(Expr::value(origin.to_owned()))
				.expr(Expr::value(digest.to_owned()))
				.expr(Expr::value(expires_at))
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

/// Looks up an active, unexpired viewing session cookie for a Tenant App origin.
pub async fn get_active_app_preview_session(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	tenant: &str,
	preview_id: Uuid,
	cookie_digest: &str,
) -> Result<Option<AppPreviewSession>> {
	let query = Query::select()
		.columns([
			Alias::new("id"),
			Alias::new("subject"),
			Alias::new("credential_id"),
			Alias::new("origin"),
			Alias::new("expires_at"),
		])
		.from(Alias::new("core_preview_sessions"))
		.and_where(Expr::col(Alias::new("preview_id")).eq(Expr::value(preview_id)))
		.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(cookie_digest)))
		.and_where(Expr::cust("expires_at > CURRENT_TIMESTAMP"))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	let row: Option<PreviewSessionRaw> = crate::database::native::query_as(&query)
		.columns(&["id", "subject", "credential_id", "origin", "expires_at"])
		.fetch_optional(pool.in_scope_with(outside, &TenancyScope::tenant(tenant)?))
		.await?;
	Ok(row.map(|raw| AppPreviewSession {
		id: raw.id,
		subject: raw.subject,
		credential_id: raw.credential_id,
		origin: raw.origin,
		expires_at: raw.expires_at,
	}))
}

/// Lists all stored `kind = 'app'` Registry versions for one Tenant.
pub async fn list_all_app_versions(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
) -> Result<Vec<StoredAppVersion>> {
	let rows = Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.to_owned()))
		.filter(Definition::field_kind().eq(DefinitionKind::App))
		.order_by(&["id", "version"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	rows.into_iter()
		.map(|row| StoredAppVersion::from_metadata(row.metadata.0))
		.collect()
}

/// Lists stored `kind = 'app'` versions for one `app_id` in `tenant`.
pub async fn list_app_versions(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	app_id: &str,
) -> Result<Vec<StoredAppVersion>> {
	let rows = Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.to_owned()))
		.filter(Definition::field_kind().eq(DefinitionKind::App))
		.filter(Definition::field_id().eq(app_id.to_owned()))
		.order_by(&["version"])
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	rows.into_iter()
		.map(|row| StoredAppVersion::from_metadata(row.metadata.0))
		.collect()
}

/// Every Tenant's app versions taken from the Listing `key`. Only a Deployment
/// transaction sees more than one Tenant.
pub async fn list_versions_of_listing(
	tx: &mut crate::database::native::Transaction,
	key: &str,
) -> Result<Vec<(String, StoredAppVersion)>> {
	let query = Query::select()
		.columns([Alias::new("tenant"), Alias::new("metadata")])
		.from(Alias::new("registry"))
		.and_where(Expr::col(Alias::new("kind")).eq(Expr::value("app")))
		.and_where(Expr::cust("metadata #>> '{config,listing,key}'").eq(Expr::value(key)))
		.order_by(Alias::new("tenant"), Order::Asc)
		.to_string(PostgresQueryBuilder);
	let rows: Vec<(String, Value)> = crate::database::native::query_as(&query)
		.columns(&["tenant", "metadata"])
		.fetch_all(&mut *tx)
		.await?;
	rows.into_iter()
		.map(|(tenant, metadata)| Ok((tenant, StoredAppVersion::from_metadata(metadata)?)))
		.collect()
}

pub async fn get_app_version(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	app_id: &str,
	version: &str,
) -> Result<Option<StoredAppVersion>> {
	Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.to_owned()))
		.filter(Definition::field_kind().eq(DefinitionKind::App))
		.filter(Definition::field_id().eq(app_id.to_owned()))
		.filter(Definition::field_version().eq(version.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(|row| StoredAppVersion::from_metadata(row.metadata.0))
		.transpose()
}

/// Stores a new app version. False when the Registry has an entry of any kind
/// under its id and version, which stays as it is.
pub async fn insert_app_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	stored: &StoredAppVersion,
) -> Result<bool> {
	insert_definition(
		tx,
		tenant,
		&stored.manifest.reference(),
		REGISTRY_KIND,
		stored.to_metadata()?,
	)
	.await
}

async fn insert_definition(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	reference: &EntityRef,
	kind: &str,
	metadata: Value,
) -> Result<bool> {
	let (sql, values) = Query::insert()
		.into_table(Alias::new("registry"))
		.columns(["tenant", "id", "version", "kind", "metadata"].map(Alias::new))
		.from_subquery(
			Query::select()
				.expr(Expr::value(tenant.to_owned()))
				.expr(Expr::value(reference.id.clone()))
				.expr(Expr::value(reference.version.clone()))
				.expr(Expr::value(kind.to_owned()))
				.expr(Expr::value(metadata))
				.to_owned(),
		)
		.on_conflict(
			OnConflict::columns(["tenant", "id", "version"].map(Alias::new))
				.do_nothing()
				.to_owned(),
		)
		.build(PostgresQueryBuilder);
	let inserted = tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?
		.rows_affected;
	Ok(inserted == 1)
}

/// Changes the approval or the withdrawal of a stored app version. The caller
/// read `stored` under [`lock_app`].
pub async fn update_app_version(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	stored: &StoredAppVersion,
) -> Result<()> {
	let (sql, values) = Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.to_owned()))
		.filter(Definition::field_kind().eq(DefinitionKind::App))
		.filter(Definition::field_id().eq(stored.manifest.id.clone()))
		.filter(Definition::field_version().eq(stored.manifest.version.clone()))
		.update_fields_query([(Definition::field_metadata(), Json(stored.to_metadata()?))])
		.map_err(framework)?
		.build(PostgresQueryBuilder);
	let updated = tx
		.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?
		.rows_affected;
	if updated == 1 {
		return Ok(());
	}
	Err(Error::Conflict(format!(
		"app version '{}@{}' is gone",
		stored.manifest.id, stored.manifest.version
	)))
}

/// Registers every bundled Script tool of an app version whose approval the
/// caller commits. Their example tests passed when the version was imported.
pub async fn register_bundled_script_tools(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	manifest: &AppManifest,
	deployment: &str,
	sources: &BTreeMap<String, String>,
) -> Result<()> {
	let entries = aidash_application::apps::bundled_tool_entries(manifest, deployment, |path| {
		sources.get(path).cloned()
	})?;
	for entry in entries {
		let reference = EntityRef::from(&entry);
		let metadata = serde_json::to_value(&entry)?;
		if insert_definition(&mut *tx, tenant, &reference, &entry.kind, metadata).await? {
			continue;
		}
		// Approved on another Node before, the tool is there already.
		let registered = Definition::objects()
			.filter(Definition::field_tenant().eq(tenant.to_owned()))
			.filter(Definition::field_id().eq(reference.id.clone()))
			.filter(Definition::field_version().eq(reference.version.clone()))
			.all_with_executor(&mut *tx)
			.await
			.map_err(framework)?;
		if !registered
			.iter()
			.any(|row| bundled_app(row).as_ref() == Some(&manifest.reference()))
		{
			return Err(Error::Conflict(format!(
				"the Registry has another entry '{}@{}', which the app's tool would replace",
				reference.id, reference.version
			)));
		}
	}
	Ok(())
}

/// The app version a registered Script tool belongs to.
fn bundled_app(row: &Definition) -> Option<EntityRef> {
	let app = row.metadata.0.pointer("/config/transport/bundled_app")?;
	serde_json::from_value(app.clone()).ok()
}

/// Removes all bundled Script tools registered for `(app_id, app_version)`
/// (cascade cleanup on withdrawal or removal).
pub async fn delete_bundled_script_tools(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	app_id: &str,
	app_version: &str,
) -> Result<usize> {
	let rows = Definition::objects()
		.filter(Definition::field_tenant().eq(tenant.to_owned()))
		.filter(Definition::field_kind().eq(DefinitionKind::Tool))
		.filter(Definition::field_version().eq(app_version.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?;
	let mut removed = 0;
	for row in rows {
		if bundled_app(&row).is_some_and(|app| app.id == app_id && app.version == app_version) {
			let (sql, values) = Definition::objects()
				.filter(Definition::field_tenant().eq(tenant.to_owned()))
				.filter(Definition::field_kind().eq(DefinitionKind::Tool))
				.filter(Definition::field_id().eq(row.id))
				.filter(Definition::field_version().eq(row.version))
				.delete_query()
				.map_err(framework)?
				.build(PostgresQueryBuilder);
			let count = tx
				.execute(&sql, convert_values(values))
				.await
				.map_err(framework)?
				.rows_affected;
			removed += count as usize;
		}
	}
	Ok(removed)
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::first_choice("1.0.0", None, STARTING, None, "2.0.0", Some("1.0.0"))]
	#[case::replacement_starts(
		"2.0.0",
		Some("1.0.0"),
		STARTING,
		Some("1.0.0"),
		"3.0.0",
		Some("1.0.0")
	)]
	#[case::replacement_ran("2.0.0", Some("1.0.0"), "running", None, "3.0.0", Some("2.0.0"))]
	#[case::back_before_it_ran("2.0.0", Some("1.0.0"), STARTING, Some("1.0.0"), "1.0.0", None)]
	fn a_version_answers_until_its_replacement_ran(
		#[case] version: &str,
		#[case] previous: Option<&str>,
		#[case] pod_status: &str,
		#[case] answering: Option<&str>,
		#[case] next: &str,
		#[case] kept: Option<&str>,
	) {
		let row = ServingVersionRecord {
			tenant: "acme".into(),
			app_id: "acme.board".into(),
			source: AppSource::Marketplace,
			version_id: Some(Uuid::nil()),
			version: Some(version.into()),
			previous_version: previous.map(str::to_owned),
			selected_by: None,
			selected_at: None,
			withdrawn_reason: None,
			withdrawn_at: None,
			always_on: false,
			pod_status: pod_status.into(),
			updated_at: DateTime::UNIX_EPOCH,
		};
		assert_eq!(row.answering_meanwhile(), answering);
		assert_eq!(row.last_run_before(next).as_deref(), kept);
	}
}
