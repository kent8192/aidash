//! Caller identity shape, Placement-scoped Node narrowing, token claims, and
//! notification validation for the App API (#1866 d4, d6, d13, d16).
use super::effects::{AidashDataKind, DeclaredEffect, DeclaredEffects};
use crate::{Error, Result, nodes::NodeName};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

pub const MAX_NOTIFICATION_TITLE_CHARS: usize = 200;
pub const MAX_NOTIFICATION_BODY_CHARS: usize = 2_000;
pub const MAX_NOTIFICATION_LINK_BYTES: usize = 1_024;

/// How an App API call reached the server (#1655 d26, #1866 d4, d6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppCallerKind {
	/// Dashboard's own browser OIDC session (full user-facing scope).
	BrowserSession,
	/// Viewer Token minted for an App Placement (#1658, #1866 d16).
	ViewerToken,
	/// Tested Script tool running under a Run (#1657).
	ScriptRun,
	/// Inline Router/Watcher script without a registered version: Records only (#1866 d6).
	InlineScript,
}

/// Which Tenant-local Nodes an App Placement may reach (#1866 d4, d16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum PlacementScope {
	/// Node Placement: reaches strictly one Node.
	Node {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		placement_id: Option<Uuid>,
		node: NodeName,
	},
	/// Tenant Placement: reaches all readable local Nodes when `allowed_nodes`
	/// is `None`, or strictly the approved/narrowed subset when `Some`.
	Tenant {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		placement_id: Option<Uuid>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		allowed_nodes: Option<BTreeSet<NodeName>>,
	},
}

impl PlacementScope {
	pub fn placement_id(&self) -> Option<Uuid> {
		match self {
			Self::Node { placement_id, .. } | Self::Tenant { placement_id, .. } => *placement_id,
		}
	}

	pub fn allows_node(&self, node: &NodeName) -> bool {
		match self {
			Self::Node { node: allowed, .. } => allowed == node,
			Self::Tenant { allowed_nodes, .. } => match allowed_nodes {
				None => true,
				Some(set) => set.contains(node),
			},
		}
	}

	pub fn narrow_nodes(&self, candidates: &[NodeName]) -> Vec<NodeName> {
		candidates
			.iter()
			.filter(|node| self.allows_node(node))
			.cloned()
			.collect()
	}
}

/// Verified caller scope attached to every App API request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppCallerScope {
	pub caller_kind: AppCallerKind,
	pub app_version_id: Option<Uuid>,
	pub placement: Option<PlacementScope>,
	pub placement_settings: Value,
	/// `None` means no effect manifest restriction (direct browser session).
	pub declared_effects: Option<DeclaredEffects>,
	pub run_id: Option<Uuid>,
	pub run_task_id: Option<Uuid>,
	pub duty_id: Option<Uuid>,
	pub script_tool_version: Option<String>,
}

impl AppCallerScope {
	/// Direct dashboard browser session: unrestricted by declared effects or Placement.
	pub fn browser_session() -> Self {
		Self {
			caller_kind: AppCallerKind::BrowserSession,
			app_version_id: None,
			placement: None,
			placement_settings: Value::Object(serde_json::Map::new()),
			declared_effects: None,
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
		}
	}

	/// Inline Router/Watcher code without a version: Records only (#1866 d6).
	pub fn inline_script(run_id: Uuid, run_task_id: Option<Uuid>, duty_id: Option<Uuid>) -> Self {
		Self {
			caller_kind: AppCallerKind::InlineScript,
			app_version_id: None,
			placement: None,
			placement_settings: Value::Object(serde_json::Map::new()),
			declared_effects: Some(DeclaredEffects::new([DeclaredEffect::RecordsRead])),
			run_id: Some(run_id),
			run_task_id,
			duty_id,
			script_tool_version: None,
		}
	}

	pub fn require_records_read(&self) -> Result<()> {
		match &self.declared_effects {
			None => Ok(()),
			Some(effects) if effects.allows_records_read() => Ok(()),
			Some(_) => Err(Error::Invalid(
				"declared effect 'records:read' is required".into(),
			)),
		}
	}

	pub fn require_records_write(&self) -> Result<()> {
		if self.caller_kind == AppCallerKind::InlineScript {
			return Err(Error::Invalid(
				"inline scripts may only read Records".into(),
			));
		}
		match &self.declared_effects {
			None => Ok(()),
			Some(effects) if effects.allows_records_write() => Ok(()),
			Some(_) => Err(Error::Invalid(
				"declared effect 'records:write' is required".into(),
			)),
		}
	}

	pub fn require_aidash(&self, kind: AidashDataKind) -> Result<()> {
		if self.caller_kind == AppCallerKind::InlineScript {
			return Err(Error::Invalid(format!(
				"inline scripts may read Records only, not Aidash data '{}'",
				kind.as_str()
			)));
		}
		match &self.declared_effects {
			None => Ok(()),
			Some(effects) if effects.allows_aidash(kind) => Ok(()),
			Some(_) => Err(Error::Invalid(format!(
				"declared effect 'aidash:{}' is required",
				kind.as_str()
			))),
		}
	}

	pub fn require_notify(&self) -> Result<()> {
		if self.caller_kind == AppCallerKind::InlineScript {
			return Err(Error::Invalid("inline scripts may not call notify".into()));
		}
		match &self.declared_effects {
			None => Ok(()),
			Some(effects) if effects.allows_notify() => Ok(()),
			Some(_) => Err(Error::Invalid(
				"declared effect 'notify' is required".into(),
			)),
		}
	}

	pub fn require_node(&self, node: &NodeName) -> Result<()> {
		match &self.placement {
			None => Ok(()),
			Some(placement) if placement.allows_node(node) => Ok(()),
			Some(_) => Err(Error::Invalid(format!(
				"node '{node}' is outside this Placement's scope"
			))),
		}
	}

	pub fn allows_node(&self, node: &NodeName) -> bool {
		self.placement
			.as_ref()
			.is_none_or(|placement| placement.allows_node(node))
	}
}

/// Signed bearer token claims for App API scoped callers (#1866 d16, d19).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppTokenClaims {
	pub tenant: String,
	pub subject: String,
	pub caller_kind: AppCallerKind,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub app_version_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub placement: Option<PlacementScope>,
	#[serde(default)]
	pub placement_settings: Value,
	pub declared_effects: DeclaredEffects,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub run_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub run_task_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub duty_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub script_tool_version: Option<String>,
	pub exp: i64,
}

impl AppTokenClaims {
	pub fn into_scope(self) -> AppCallerScope {
		let declared_effects = if self.caller_kind == AppCallerKind::InlineScript {
			// Inline scripts can never widen past Records even if a claim listed more.
			DeclaredEffects::new([DeclaredEffect::RecordsRead])
		} else {
			self.declared_effects
		};
		AppCallerScope {
			caller_kind: self.caller_kind,
			app_version_id: self.app_version_id,
			placement: self.placement,
			placement_settings: if self.placement_settings.is_null() {
				Value::Object(serde_json::Map::new())
			} else {
				self.placement_settings
			},
			declared_effects: Some(declared_effects),
			run_id: self.run_id,
			run_task_id: self.run_task_id,
			duty_id: self.duty_id,
			script_tool_version: self.script_tool_version,
		}
	}
}

/// Validates notification title and body length and non-emptiness (#1866 d13).
pub fn validate_notification_text(title: &str, body: &str) -> Result<()> {
	let trimmed = title.trim();
	if trimmed.is_empty() {
		return Err(Error::Invalid(
			"notification title must not be empty".into(),
		));
	}
	if trimmed.chars().count() > MAX_NOTIFICATION_TITLE_CHARS {
		return Err(Error::Invalid(format!(
			"notification title exceeds {MAX_NOTIFICATION_TITLE_CHARS} characters"
		)));
	}
	if trimmed.chars().any(char::is_control) {
		return Err(Error::Invalid(
			"notification title must not contain control characters".into(),
		));
	}
	if body.chars().count() > MAX_NOTIFICATION_BODY_CHARS {
		return Err(Error::Invalid(format!(
			"notification body exceeds {MAX_NOTIFICATION_BODY_CHARS} characters"
		)));
	}
	Ok(())
}

/// Validates an in-app notification link as a safe relative dashboard path (#1866 d13).
pub fn validate_notification_link(link: &str) -> Result<String> {
	if link.is_empty() || link.len() > MAX_NOTIFICATION_LINK_BYTES {
		return Err(Error::Invalid(format!(
			"notification link must be 1..={MAX_NOTIFICATION_LINK_BYTES} bytes"
		)));
	}
	if !link.starts_with('/') || link.starts_with("//") {
		return Err(Error::Invalid(
			"notification link must be a single-slash relative path".into(),
		));
	}
	if link
		.chars()
		.any(|c| c.is_control() || c == '\\' || c.is_whitespace())
	{
		return Err(Error::Invalid(
			"notification link contains invalid characters".into(),
		));
	}
	// Reject percent-encoded backslashes or leading scheme-like prefixes before query/hash.
	if link
		.as_bytes()
		.windows(3)
		.any(|window| window.eq_ignore_ascii_case(b"%5c"))
	{
		return Err(Error::Invalid(
			"notification link must not contain percent-encoded backslashes".into(),
		));
	}
	let path_only = link.split(['?', '#']).next().unwrap_or(link);
	if path_only.contains(':') {
		return Err(Error::Invalid(
			"notification link path must not contain a scheme separator".into(),
		));
	}
	Ok(link.to_owned())
}
