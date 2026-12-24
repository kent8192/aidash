//! App Trials (#1658 decision 44): a person who may approve an app looks at a
//! version that is not in service, on real data and read-only.
//!
//! A trial is opened like an App Placement, under an id of its own that no list
//! of Placements shows. Only the person who opened it can use it.
use super::{
	builtins::{self, BuiltinAppPackage},
	models::AppTrialRow,
	pod_runtime,
	reach::Viewer,
	repository::{self, StoredAppVersion, StoredPlacement},
	service::{
		AppPlacementDto, TenantAppsError, TenantAppsResult, placement_dto,
		require_catalog_approver, scoped,
	},
};
use crate::{
	Error, Result,
	authorization::{access::Access, catalog, identity::SubjectIdentity},
	federation::Federation,
	registry::Entry,
};
use aidash_application::OutsideTx;
use aidash_domain::{
	ForbiddenReason,
	app_api::{AppCallerKind, AppCallerScope, PlacementScope},
	apps::{
		PlacementScopeKind, PlacementSpec, ViewerAccess, narrow_allowed_nodes,
		validate_placement_settings,
	},
	nodes::NodeName,
	registry::EntityRef,
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{
		backends::TransactionExecutor,
		orm::{Json, Model, execution::convert_values},
	},
	query::{PostgresQueryBuilder, QueryStatementBuilder},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

/// Where to try the version: as one of the app's Placements, or in a Node with
/// settings of its own.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenTrialRequest {
	/// Takes the Nodes and the settings of this Placement.
	#[serde(default)]
	pub placement_id: Option<Uuid>,
	/// Required without a Placement.
	#[serde(default)]
	pub node: Option<String>,
	/// Replaces the settings of the Placement, if both are given.
	#[serde(default)]
	pub settings: Option<Value>,
}

/// A trial its viewer may still use.
pub struct OpenTrial {
	/// The place the version is shown in. Its id is the trial's.
	pub placement: StoredPlacement,
	pub version: StoredAppVersion,
}

fn framework(error: impl Into<FrameworkError>) -> Error {
	error.into().into()
}

fn placement_of(subject: &str, spec: PlacementSpec, version: &StoredAppVersion) -> StoredPlacement {
	let now = Utc::now();
	StoredPlacement {
		spec,
		source: version.source,
		revision: 1,
		created_by: subject.to_owned(),
		created_at: now,
		updated_by: subject.to_owned(),
		updated_at: now,
	}
}

async fn serving_id(access: &mut Access, app_id: &str) -> Result<Option<Uuid>> {
	let tenant = access.identity.tenant.clone();
	Ok(
		repository::get_serving_version(&mut **access.tx, &tenant, app_id)
			.await?
			.and_then(|serving| serving.version_id),
	)
}

/// The place of trial `id`, if this person opened it.
pub async fn placement(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	id: Uuid,
) -> Result<Option<(PlacementSpec, String)>> {
	AppTrialRow::objects()
		.filter(AppTrialRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppTrialRow::field_subject().eq(subject.to_owned()))
		.filter(AppTrialRow::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.map(|row| Ok((serde_json::from_value(row.spec.0)?, row.version)))
		.transpose()
}

/// The configuration of the Placement or trial `id`, as its viewer reads it.
pub async fn spec_of_place(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subject: &str,
	id: Uuid,
) -> Result<Option<PlacementSpec>> {
	if let Some(placed) = repository::get_placement(&mut *tx, tenant, id).await? {
		return Ok(Some(placed.spec));
	}
	Ok(placement(tx, tenant, subject, id)
		.await?
		.map(|(spec, _)| spec))
}

/// Trial `id` as this person may use it now. A trial ends when its version goes
/// into service or is withdrawn, or when the person may no longer approve it.
pub(crate) async fn load(access: &mut Access, id: Uuid) -> Result<Option<OpenTrial>> {
	let (tenant, subject) = (
		access.identity.tenant.clone(),
		access.identity.subject.clone(),
	);
	let Some((spec, version)) = placement(&mut **access.tx, &tenant, &subject, id).await? else {
		return Ok(None);
	};
	let version =
		repository::get_app_version(access.tx.native_mut(), &tenant, &spec.app_id, &version)
			.await?
			.filter(|version| !version.withdrawn);
	let Some(version) = version else {
		return Ok(None);
	};
	if serving_id(access, &spec.app_id).await? == Some(version.version_id) {
		return Ok(None);
	}
	require_catalog_approver(
		access,
		&spec.app_id,
		&version.manifest.version,
		version.source,
	)
	.await?;
	let placement = placement_of(&subject, spec, &version);
	require_view(access, &placement).await?;
	Ok(Some(OpenTrial { placement, version }))
}

/// The trial a page's token was minted for, while it lasts.
pub(crate) async fn of_token(
	access: &mut Access,
	app: &EntityRef,
	placement: &PlacementScope,
) -> Result<Option<OpenTrial>> {
	let Some(id) = placement.placement_id() else {
		return Ok(None);
	};
	Ok(load(access, id)
		.await?
		.filter(|trial| trial.version.manifest.reference() == *app))
}

/// The Script tool `tool`, for a caller who may do `action` with it. A bundled
/// tool is registered when its app version is approved, so a trial finds it in
/// the version it shows. The effects of the trial's token still bound the call.
pub(crate) async fn script_tool(
	access: &mut Access,
	scope: &AppCallerScope,
	deployment: &str,
	tool: &EntityRef,
	action: &str,
) -> Result<Entry> {
	let trial = match (scope.caller_kind, &scope.app, &scope.placement) {
		(AppCallerKind::ViewerToken, Some(app), Some(placement)) => {
			of_token(access, app, placement).await?
		}
		_ => None,
	};
	let Some(OpenTrial { version, .. }) = trial else {
		return catalog::entry(access, tool, action).await;
	};
	let entry =
		aidash_application::apps::bundled_tool_entries(&version.manifest, deployment, |path| {
			version.bundled_tool_sources.get(path).cloned()
		})?
		.into_iter()
		.find(|entry| EntityRef::from(entry) == *tool)
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))?;
	let resource = catalog::resource(access, &entry);
	access.require(&resource, action).await?;
	Ok(entry)
}

async fn require_view(access: &mut Access, placement: &StoredPlacement) -> Result<()> {
	if Viewer::of(access).await?.admitted_by(placement, None) {
		Ok(())
	} else {
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	}
}

/// Ends every trial of a version, because it is in service now.
pub async fn end(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	app_id: &str,
	version: &str,
) -> Result<()> {
	let (sql, values) = AppTrialRow::objects()
		.filter(AppTrialRow::field_tenant().eq(tenant.to_owned()))
		.filter(AppTrialRow::field_app_id().eq(app_id.to_owned()))
		.filter(AppTrialRow::field_version().eq(version.to_owned()))
		.delete_query()
		.map_err(framework)?
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values))
		.await
		.map_err(framework)?;
	Ok(())
}

/// Opens, or opens again, this person's trial of `version`. The answer reads like
/// a Placement, and a ticket for its id shows the version.
pub async fn open(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	packages: &[BuiltinAppPackage],
	app_id: &str,
	version: &str,
	input: OpenTrialRequest,
) -> TenantAppsResult<AppPlacementDto> {
	if builtins::find_builtin(packages, app_id).is_some() {
		return Err(TenantAppsError::invalid(
			"BUILTIN_VERSION_FIXED",
			"a built-in app has no version that is not in service",
		));
	}
	let node = input
		.node
		.as_deref()
		.map(NodeName::parse)
		.transpose()
		.map_err(Error::from)?;
	scoped(outside, f, identity, async |access| {
		let (tenant, subject) = (
			access.identity.tenant.clone(),
			access.identity.subject.clone(),
		);
		repository::lock_app(&mut **access.tx, &tenant, app_id).await?;
		let target = repository::get_app_version(access.tx.native_mut(), &tenant, app_id, version)
			.await?
			.ok_or_else(|| {
				Error::NotFound(format!("app version '{app_id}@{version}' not found"))
			})?;
		require_catalog_approver(access, app_id, version, target.source).await?;
		if target.withdrawn {
			return Err(TenantAppsError::withdrawn(format!(
				"app '{app_id}@{version}' has been withdrawn"
			)));
		}
		if serving_id(access, app_id).await? == Some(target.version_id) {
			return Err(TenantAppsError::conflict(
				"APP_IN_SERVICE",
				format!("app '{app_id}@{version}' is in service already"),
			));
		}
		let mut spec = match (input.placement_id, node) {
			(Some(id), None) => {
				let placement = repository::get_placement(&mut **access.tx, &tenant, id)
					.await?
					.filter(|placement| placement.spec.app_id == app_id)
					.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
				require_view(access, &placement).await?;
				placement.spec
			}
			(None, Some(node)) => PlacementSpec {
				id: Uuid::now_v7(),
				tenant: tenant.clone(),
				app_id: app_id.to_owned(),
				scope: PlacementScopeKind::Node,
				node: Some(node),
				name: target.manifest.name.clone(),
				pinned: false,
				always_on: false,
				settings: Value::Object(Default::default()),
				viewer_access: ViewerAccess::AllMembers,
				allowed_nodes: None,
			},
			_ => {
				return Err(TenantAppsError::invalid(
					"MISSING_PLACE",
					"a trial names either a Placement of the app or a Node",
				));
			}
		};
		if spec.scope == PlacementScopeKind::Tenant {
			spec.allowed_nodes =
				narrow_allowed_nodes(target.allowed_nodes.as_ref(), spec.allowed_nodes.as_ref())
					.map_err(Error::from)?;
		}
		if let Some(settings) = input.settings {
			spec.settings = settings;
		}
		// The trial is this person's alone, whoever may open the Placement.
		spec.viewer_access = ViewerAccess::AllMembers;
		let errors = validate_placement_settings(&target.manifest.settings_schema, &spec.settings);
		if !errors.is_empty() {
			return Err(TenantAppsError::SettingsValidation(errors));
		}
		let opened = AppTrialRow::objects()
			.filter(AppTrialRow::field_tenant().eq(tenant.clone()))
			.filter(AppTrialRow::field_subject().eq(subject.clone()))
			.filter(AppTrialRow::field_app_id().eq(app_id.to_owned()))
			.filter(AppTrialRow::field_version().eq(version.to_owned()))
			.all_with_executor(&mut **access.tx)
			.await
			.map_err(framework)?
			.pop();
		spec.id = opened.as_ref().map_or_else(Uuid::now_v7, |row| row.id);
		spec.validate().map_err(Error::from)?;
		let row = AppTrialRow {
			id: spec.id,
			tenant: tenant.clone(),
			subject: subject.clone(),
			app_id: app_id.to_owned(),
			version: version.to_owned(),
			spec: Json(serde_json::to_value(&spec).map_err(Error::from)?),
			updated_at: Utc::now(),
		};
		if opened.is_some() {
			AppTrialRow::objects()
				.save_with_executor(&mut **access.tx, &row)
				.await
				.map_err(framework)?;
		} else {
			AppTrialRow::objects()
				.insert_with_executor(&mut **access.tx, &row)
				.await
				.map_err(framework)?;
		}
		let placement = placement_of(&subject, spec, &target);
		require_view(access, &placement).await?;
		let (_, label) = repository::ensure_app_preview_origin(
			access.tx.native_mut(),
			&tenant,
			placement.spec.id,
			&subject,
		)
		.await?;
		let mut dto = placement_dto(
			f,
			&placement,
			&target.manifest.name,
			Some(&label),
			false,
			None,
			None,
			Some(pod_runtime::status(&tenant, app_id, version)),
		);
		dto.serving_version = Some(target.manifest.version);
		Ok(dto)
	})
	.await
}
