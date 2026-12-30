//! Built-in apps every Tenant has from the start (#1868): each gets one
//! Tenant-wide Placement with its default settings when the Tenant is created,
//! and existing Tenants get theirs at the next startup.
use super::{
	builtins,
	repository::{self, StoredPlacement, StoredPlacementChange},
	service::summarize_change,
};
use crate::{Error, Result};
use aidash_application::apps::PlacementAuditAction;
use aidash_domain::apps::{
	AppSource, PlacementScopeKind, PlacementSpec, ViewerAccess, validate_placement_settings,
};
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use serde_json::json;
use uuid::Uuid;

/// The apps placed in every Tenant.
const PLACED_IN_EVERY_TENANT: &[&str] = &["aidash.reports"];
/// Who the audit history names for these Placements.
const ACTOR: &str = "system";

/// The Placement's id, the same however often and wherever it is computed, so
/// that replicas starting together make one Placement.
pub(crate) fn placement_id(tenant: &str, app: &str) -> Uuid {
	builtins::stable_id(&format!("aidash:builtin-placement:{tenant}:{app}"))
}

/// Places the apps a Tenant lacks. One that was ever placed here is left as it
/// is, so an administrator's change or removal lasts.
pub(crate) async fn ensure(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<()> {
	for app in PLACED_IN_EVERY_TENANT {
		let package = builtins::find_builtin(builtins::shipped()?, app)
			.ok_or_else(|| Error::Invalid(format!("built-in app '{app}' is not shipped")))?;
		let id = placement_id(tenant, app);
		if !repository::list_placement_changes(&mut *tx, tenant, id)
			.await?
			.is_empty()
		{
			continue;
		}
		let spec = PlacementSpec {
			id,
			tenant: tenant.to_owned(),
			app_id: (*app).to_owned(),
			scope: PlacementScopeKind::Tenant,
			node: None,
			name: package.manifest.name.clone(),
			pinned: false,
			always_on: false,
			settings: json!({}),
			viewer_access: ViewerAccess::AllMembers,
			allowed_nodes: None,
		};
		spec.validate()?;
		if !validate_placement_settings(&package.manifest.settings_schema, &spec.settings)
			.is_empty()
		{
			return Err(Error::Invalid(format!(
				"built-in app '{app}' cannot be placed with its default settings"
			)));
		}
		let now = Utc::now();
		let placed = repository::insert_placement_if_absent(
			&mut *tx,
			&StoredPlacement {
				spec: spec.clone(),
				source: AppSource::Builtin,
				revision: 1,
				created_by: ACTOR.to_owned(),
				created_at: now,
				updated_by: ACTOR.to_owned(),
				updated_at: now,
			},
		)
		.await?;
		if !placed {
			// Another replica placed it while this one was starting.
			continue;
		}
		repository::ensure_app_preview_origin(&mut *tx, tenant, id, ACTOR).await?;
		repository::insert_placement_change(
			&mut *tx,
			tenant,
			&StoredPlacementChange {
				id: Uuid::now_v7(),
				placement_id: id,
				app_id: spec.app_id.clone(),
				action: "created".to_owned(),
				actor: ACTOR.to_owned(),
				changed_at: now,
				summary: summarize_change(PlacementAuditAction::Created, true, true, true),
				settings_changed: true,
				restriction_changed: false,
				before_spec: None,
				after_spec: Some(serde_json::to_value(&spec)?),
			},
		)
		.await?;
	}
	Ok(())
}
