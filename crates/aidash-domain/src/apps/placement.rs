//! Placement specs, scope narrowing invariants, and Serving Version transitions (#1658).
use super::manifest::AppSource;
use crate::{Error, Result, app_api::PlacementScope, nodes::NodeName};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

/// Maximum drain window when switching or withdrawing an App Pod (#1658 d12, d13).
pub const DRAIN_TIMEOUT_SECONDS: i64 = 60;

/// Whether an App Placement belongs to one Node or to the entire Tenant (#1658 d27, d28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlacementScopeKind {
	Node,
	Tenant,
}

/// Who may open an approved app version or one of its Placements (#1658 d28).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewerAccess {
	/// Any member allowed by base Tenant/Node policy.
	#[default]
	AllMembers,
	/// Strictly the named subjects or members of the named groups.
	Restricted {
		#[serde(default)]
		subjects: BTreeSet<String>,
		#[serde(default)]
		groups: BTreeSet<String>,
	},
}

impl ViewerAccess {
	/// Whether `subject` with `subject_groups` is admitted by this access restriction.
	pub fn allows(&self, subject: &str, subject_groups: &BTreeSet<String>) -> bool {
		match self {
			Self::AllMembers => true,
			Self::Restricted { subjects, groups } => {
				subjects.contains(subject)
					|| groups.iter().any(|group| subject_groups.contains(group))
			}
		}
	}
}

/// Narrow viewer access within an app version's approval. Never widens.
pub fn narrow_viewer_access(
	approved: &ViewerAccess,
	requested: &ViewerAccess,
) -> Result<ViewerAccess> {
	match (approved, requested) {
		(ViewerAccess::AllMembers, ViewerAccess::AllMembers) => Ok(ViewerAccess::AllMembers),
		(ViewerAccess::AllMembers, ViewerAccess::Restricted { subjects, groups }) => {
			Ok(ViewerAccess::Restricted {
				subjects: subjects.clone(),
				groups: groups.clone(),
			})
		}
		(ViewerAccess::Restricted { .. }, ViewerAccess::AllMembers) => Err(Error::Invalid(
			"viewer access cannot widen beyond approval".into(),
		)),
		(
			ViewerAccess::Restricted {
				subjects: approved_subjects,
				groups: approved_groups,
			},
			ViewerAccess::Restricted {
				subjects: requested_subjects,
				groups: requested_groups,
			},
		) => {
			if !requested_subjects.is_subset(approved_subjects)
				|| !requested_groups.is_subset(approved_groups)
			{
				return Err(Error::Invalid(
					"viewer access cannot widen beyond approval".into(),
				));
			}
			Ok(ViewerAccess::Restricted {
				subjects: requested_subjects.clone(),
				groups: requested_groups.clone(),
			})
		}
	}
}

/// Narrow Tenant Placement `allowed_nodes` within an app version's approval. Never widens.
///
/// `None` means all readable local Nodes; `Some(set)` limits access to strictly `set`.
pub fn narrow_allowed_nodes(
	approved: Option<&BTreeSet<NodeName>>,
	requested: Option<&BTreeSet<NodeName>>,
) -> Result<Option<BTreeSet<NodeName>>> {
	match (approved, requested) {
		(None, None) => Ok(None),
		(None, Some(set)) => Ok(Some(set.clone())),
		(Some(_), None) => Err(Error::Invalid(
			"allowed_nodes cannot widen beyond approval".into(),
		)),
		(Some(approved_set), Some(requested_set)) => {
			if !requested_set.is_subset(approved_set) {
				return Err(Error::Invalid(
					"allowed_nodes cannot widen beyond approval".into(),
				));
			}
			Ok(Some(requested_set.clone()))
		}
	}
}

/// Configuration of one App Placement inside a Node or a Tenant (#1658 d27, d28).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementSpec {
	pub id: Uuid,
	pub tenant: String,
	pub app_id: String,
	pub scope: PlacementScopeKind,
	/// Required when `scope == PlacementScopeKind::Node`; forbidden for `Tenant`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node: Option<NodeName>,
	pub name: String,
	#[serde(default)]
	pub pinned: bool,
	#[serde(default)]
	pub always_on: bool,
	#[serde(default)]
	pub settings: Value,
	#[serde(default)]
	pub viewer_access: ViewerAccess,
	/// Optional Node subset for `Tenant` Placements; must be `None` for `Node` Placements.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub allowed_nodes: Option<BTreeSet<NodeName>>,
}

impl PlacementSpec {
	/// Validate structural invariants independent of the app's settings JSON Schema.
	pub fn validate(&self) -> Result<()> {
		if self.tenant.trim().is_empty() {
			return Err(Error::Invalid("placement tenant must not be empty".into()));
		}
		if self.app_id.trim().is_empty()
			|| self
				.app_id
				.chars()
				.any(|c| c.is_control() || c.is_whitespace())
		{
			return Err(Error::Invalid("placement app_id is invalid".into()));
		}
		if self.name.trim().is_empty() || self.name.chars().any(char::is_control) {
			return Err(Error::Invalid(
				"placement name must be non-empty and contain no control characters".into(),
			));
		}
		match self.scope {
			PlacementScopeKind::Node => {
				if self.node.is_none() {
					return Err(Error::Invalid("node placement requires a node name".into()));
				}
				if self.allowed_nodes.is_some() {
					return Err(Error::Invalid(
						"node placement must not specify allowed_nodes".into(),
					));
				}
			}
			PlacementScopeKind::Tenant => {
				if self.node.is_some() {
					return Err(Error::Invalid(
						"tenant placement must not specify a single node".into(),
					));
				}
			}
		}
		if !self.settings.is_object() {
			return Err(Error::Invalid(
				"placement settings must be a JSON object".into(),
			));
		}
		Ok(())
	}

	/// Convert this Placement spec into the App API's [`PlacementScope`].
	pub fn to_placement_scope(&self) -> Result<PlacementScope> {
		self.validate()?;
		Ok(match self.scope {
			PlacementScopeKind::Node => PlacementScope::Node {
				placement_id: Some(self.id),
				node: self.node.clone().expect("validated above"),
			},
			PlacementScopeKind::Tenant => PlacementScope::Tenant {
				placement_id: Some(self.id),
				allowed_nodes: self.allowed_nodes.clone(),
			},
		})
	}
}

/// Current serving state of one Tenant App in a Tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServingVersionState {
	pub app_id: String,
	pub source: AppSource,
	pub serving_version_id: Option<Uuid>,
	pub serving_version: Option<String>,
	#[serde(default)]
	pub withdrawn: bool,
}

/// Outcome of a Serving Version change or withdrawal (#1658 d12, d13).
///
/// Withdrawing the current Serving Version never falls back automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServingVersionDecision {
	/// Serve the chosen approved version. The new Pod starts before the old drains.
	Serve {
		version_id: Uuid,
		version: String,
		drain_seconds: u64,
	},
	/// Withdrawing the current Serving Version makes the app unavailable with no fallback.
	Unavailable {
		withdrawn_version_id: Uuid,
		reason: String,
		drain_seconds: u64,
	},
}

/// Decide a forward switch or manual rollback to an approved, non-withdrawn version.
pub fn decide_serving_switch(
	version_id: Uuid,
	version: &str,
	approved: bool,
	is_withdrawn: bool,
) -> Result<ServingVersionDecision> {
	if !approved {
		return Err(Error::Invalid(
			"cannot serve an unapproved app version".into(),
		));
	}
	if is_withdrawn {
		return Err(Error::Invalid(
			"cannot serve a withdrawn app version".into(),
		));
	}
	semver::Version::parse(version).map_err(|_| {
		Error::Invalid(format!(
			"serving version '{version}' must be a valid semantic version"
		))
	})?;
	Ok(ServingVersionDecision::Serve {
		version_id,
		version: version.to_owned(),
		drain_seconds: DRAIN_TIMEOUT_SECONDS as u64,
	})
}

/// Decide the effect of withdrawing `withdrawn_version_id`.
///
/// Returns `Some(Unavailable)` if it matches the current Serving Version, never
/// selecting a fallback automatically; returns `None` if another version is serving.
pub fn decide_serving_withdrawal(
	current_serving: Option<Uuid>,
	withdrawn_version_id: Uuid,
	reason: impl Into<String>,
) -> Option<ServingVersionDecision> {
	(current_serving == Some(withdrawn_version_id)).then(|| ServingVersionDecision::Unavailable {
		withdrawn_version_id,
		reason: reason.into(),
		drain_seconds: DRAIN_TIMEOUT_SECONDS as u64,
	})
}
