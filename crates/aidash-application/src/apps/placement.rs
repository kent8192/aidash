//! Placement creation, update, removal, JSON Schema validation, and audit deltas (#1658 d27, d28, d34).
use crate::{Error, Result};
use aidash_domain::{
	apps::{
		AppSource, PlacementScopeKind, PlacementSpec, SettingsValidationError, ViewerAccess,
		narrow_allowed_nodes, narrow_viewer_access, validate_placement_settings,
	},
	nodes::NodeName,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

/// Approval envelope governing Placements of one Tenant App.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppApproval {
	pub app_id: String,
	pub source: AppSource,
	pub version_id: Uuid,
	pub version: String,
	pub approved: bool,
	pub withdrawn: bool,
	pub settings_schema: Value,
	pub viewer_access: ViewerAccess,
	pub allowed_nodes: Option<BTreeSet<NodeName>>,
}

impl AppApproval {
	fn ensure_placeable(&self) -> Result<()> {
		if self.withdrawn {
			return Err(Error::Conflict(format!(
				"app '{}' version '{}' has been withdrawn",
				self.app_id, self.version
			)));
		}
		if self.source == AppSource::Marketplace && !self.approved {
			return Err(Error::Conflict(format!(
				"marketplace app '{}' is not approved",
				self.app_id
			)));
		}
		Ok(())
	}
}

/// Persisted App Placement record with ownership and audit metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementRecord {
	pub spec: PlacementSpec,
	pub preview_label: Option<String>,
	pub created_by: String,
	pub updated_by: String,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

/// Inputs for creating a new App Placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatePlacementInput {
	pub tenant: String,
	pub app_id: String,
	pub scope: PlacementScopeKind,
	pub node: Option<NodeName>,
	pub name: String,
	pub pinned: bool,
	pub always_on: bool,
	pub settings: Value,
	pub viewer_access: ViewerAccess,
	pub allowed_nodes: Option<BTreeSet<NodeName>>,
	pub actor: String,
}

/// Inputs for updating an existing App Placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePlacementInput {
	pub placement_id: Uuid,
	pub tenant: String,
	pub name: Option<String>,
	pub pinned: Option<bool>,
	pub always_on: Option<bool>,
	pub settings: Option<Value>,
	pub viewer_access: Option<ViewerAccess>,
	/// `None` leaves `allowed_nodes` unchanged; `Some(None)` clears the subset restriction.
	pub allowed_nodes: Option<Option<BTreeSet<NodeName>>>,
	pub actor: String,
}

/// Inputs for removing an existing App Placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovePlacementInput {
	pub placement_id: Uuid,
	pub tenant: String,
	pub actor: String,
}

/// Lifecycle action recorded in a Placement audit delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementAuditAction {
	Created,
	Updated,
	Removed,
}

/// Immutable before/after record of who changed a Placement and when (#1658 d27).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementAuditDelta {
	pub placement_id: Uuid,
	pub tenant: String,
	pub app_id: String,
	pub action: PlacementAuditAction,
	pub actor: String,
	pub at: DateTime<Utc>,
	pub before: Option<PlacementSpec>,
	pub after: Option<PlacementSpec>,
}

/// Storage and authorization port for App Placement mutations.
#[async_trait]
pub trait PlacementRepository: Send {
	/// Verify `actor` may manage Placements in the target Node or Tenant scope.
	async fn require_manage(
		&self,
		tenant: &str,
		scope: PlacementScopeKind,
		node: Option<&NodeName>,
		actor: &str,
	) -> Result<()>;

	/// Verify `actor` may toggle a Placement's `always_on` hint (Tenant Administrator).
	async fn require_always_on(&self, tenant: &str, actor: &str) -> Result<()>;

	/// Load the current approval envelope and `settings_schema` for `app_id`.
	async fn load_approval(&self, tenant: &str, app_id: &str) -> Result<AppApproval>;

	/// Fetch an existing Placement belonging to `tenant`.
	async fn get(&self, tenant: &str, placement_id: Uuid) -> Result<Option<PlacementRecord>>;

	/// Persist a created or updated Placement together with its audit delta atomically.
	async fn save(&mut self, record: &PlacementRecord, audit: &PlacementAuditDelta) -> Result<()>;

	/// Remove a Placement belonging to `tenant` together with its audit delta atomically.
	async fn delete(
		&mut self,
		tenant: &str,
		placement_id: Uuid,
		audit: &PlacementAuditDelta,
	) -> Result<()>;
}

/// Format structured settings validation errors into a readable error summary.
pub fn format_settings_errors(errors: &[SettingsValidationError]) -> String {
	errors
		.iter()
		.map(|error| {
			let path = if error.path.is_empty() {
				"/"
			} else {
				error.path.as_str()
			};
			format!("{path}: {} ({})", error.message, error.code)
		})
		.collect::<Vec<_>>()
		.join("; ")
}

fn require_actor(actor: &str) -> Result<()> {
	if actor.trim().is_empty() {
		return Err(Error::Unauthorized);
	}
	Ok(())
}

/// Create a Placement after checking authorization, approval narrowing, and settings JSON Schema.
pub async fn create_placement(
	repo: &mut dyn PlacementRepository,
	input: CreatePlacementInput,
	now: DateTime<Utc>,
) -> Result<(PlacementRecord, PlacementAuditDelta)> {
	require_actor(&input.actor)?;
	repo.require_manage(
		&input.tenant,
		input.scope,
		input.node.as_ref(),
		&input.actor,
	)
	.await?;
	if input.always_on {
		repo.require_always_on(&input.tenant, &input.actor).await?;
	}
	let approval = repo.load_approval(&input.tenant, &input.app_id).await?;
	approval.ensure_placeable()?;

	let viewer_access = narrow_viewer_access(&approval.viewer_access, &input.viewer_access)?;
	let allowed_nodes = match input.scope {
		PlacementScopeKind::Node => {
			if input.allowed_nodes.is_some() {
				return Err(Error::Invalid(
					"node placement must not specify allowed_nodes".into(),
				));
			}
			None
		}
		PlacementScopeKind::Tenant => narrow_allowed_nodes(
			approval.allowed_nodes.as_ref(),
			input.allowed_nodes.as_ref(),
		)?,
	};

	let settings_errors = validate_placement_settings(&approval.settings_schema, &input.settings);
	if !settings_errors.is_empty() {
		return Err(Error::Invalid(format_settings_errors(&settings_errors)));
	}

	let spec = PlacementSpec {
		id: Uuid::now_v7(),
		tenant: input.tenant.clone(),
		app_id: input.app_id.clone(),
		scope: input.scope,
		node: input.node,
		name: input.name,
		pinned: input.pinned,
		always_on: input.always_on,
		settings: input.settings,
		viewer_access,
		allowed_nodes,
	};
	spec.validate()?;

	let record = PlacementRecord {
		spec: spec.clone(),
		preview_label: None,
		created_by: input.actor.clone(),
		updated_by: input.actor.clone(),
		created_at: now,
		updated_at: now,
	};
	let audit = PlacementAuditDelta {
		placement_id: spec.id,
		tenant: input.tenant,
		app_id: input.app_id,
		action: PlacementAuditAction::Created,
		actor: input.actor,
		at: now,
		before: None,
		after: Some(spec),
	};
	repo.save(&record, &audit).await?;
	Ok((record, audit))
}

/// Update a Placement after re-checking authorization, approval narrowing, and settings JSON Schema.
pub async fn update_placement(
	repo: &mut dyn PlacementRepository,
	input: UpdatePlacementInput,
	now: DateTime<Utc>,
) -> Result<(PlacementRecord, PlacementAuditDelta)> {
	require_actor(&input.actor)?;
	let existing = repo
		.get(&input.tenant, input.placement_id)
		.await?
		.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
	repo.require_manage(
		&input.tenant,
		existing.spec.scope,
		existing.spec.node.as_ref(),
		&input.actor,
	)
	.await?;
	let approval = repo
		.load_approval(&input.tenant, &existing.spec.app_id)
		.await?;
	approval.ensure_placeable()?;

	let mut after = existing.spec.clone();
	if let Some(name) = input.name {
		after.name = name;
	}
	if let Some(pinned) = input.pinned {
		after.pinned = pinned;
	}
	if let Some(always_on) = input.always_on
		&& always_on != after.always_on
	{
		repo.require_always_on(&input.tenant, &input.actor).await?;
		after.always_on = always_on;
	}
	if let Some(settings) = input.settings {
		let settings_errors = validate_placement_settings(&approval.settings_schema, &settings);
		if !settings_errors.is_empty() {
			return Err(Error::Invalid(format_settings_errors(&settings_errors)));
		}
		after.settings = settings;
	}
	if let Some(viewer_access) = input.viewer_access {
		after.viewer_access = narrow_viewer_access(&approval.viewer_access, &viewer_access)?;
	}
	if let Some(allowed_nodes) = input.allowed_nodes {
		after.allowed_nodes = match after.scope {
			PlacementScopeKind::Node => {
				if allowed_nodes.is_some() {
					return Err(Error::Invalid(
						"node placement must not specify allowed_nodes".into(),
					));
				}
				None
			}
			PlacementScopeKind::Tenant => {
				narrow_allowed_nodes(approval.allowed_nodes.as_ref(), allowed_nodes.as_ref())?
			}
		};
	}
	after.validate()?;

	let record = PlacementRecord {
		spec: after.clone(),
		preview_label: existing.preview_label,
		created_by: existing.created_by,
		updated_by: input.actor.clone(),
		created_at: existing.created_at,
		updated_at: now,
	};
	let audit = PlacementAuditDelta {
		placement_id: after.id,
		tenant: input.tenant,
		app_id: after.app_id.clone(),
		action: PlacementAuditAction::Updated,
		actor: input.actor,
		at: now,
		before: Some(existing.spec),
		after: Some(after),
	};
	repo.save(&record, &audit).await?;
	Ok((record, audit))
}

/// Remove a Placement after verifying management authority and record its audit delta.
pub async fn remove_placement(
	repo: &mut dyn PlacementRepository,
	input: RemovePlacementInput,
	now: DateTime<Utc>,
) -> Result<PlacementAuditDelta> {
	require_actor(&input.actor)?;
	let existing = repo
		.get(&input.tenant, input.placement_id)
		.await?
		.ok_or_else(|| Error::NotFound("app placement not found".into()))?;
	repo.require_manage(
		&input.tenant,
		existing.spec.scope,
		existing.spec.node.as_ref(),
		&input.actor,
	)
	.await?;
	let audit = PlacementAuditDelta {
		placement_id: existing.spec.id,
		tenant: input.tenant.clone(),
		app_id: existing.spec.app_id.clone(),
		action: PlacementAuditAction::Removed,
		actor: input.actor,
		at: now,
		before: Some(existing.spec),
		after: None,
	};
	repo.delete(&input.tenant, input.placement_id, &audit)
		.await?;
	Ok(audit)
}
