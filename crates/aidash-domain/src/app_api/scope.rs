//! Caller identity shape, Placement-scoped Node narrowing, token claims, and
//! notification validation for the App API (#1866 d4, d6, d13, d16).
use super::effects::{AidashDataKind, DeclaredEffect, DeclaredEffects};
use super::flows::{ApprovedFlow, FlowSource};
use crate::{Error, Result, nodes::NodeName, registry::EntityRef};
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
	/// The app version `app_version_id` stands for, set by the server that
	/// issued the token. Tools an app brings may only be called with it.
	pub app: Option<EntityRef>,
	pub placement: Option<PlacementScope>,
	pub placement_settings: Value,
	/// The Node a command's Run works on. The caller changes no other Node,
	/// whatever the acting person may reach (#1657), and reads in another one
	/// only what `data_flows` name ([`Self::reads_node`]).
	pub node: Option<NodeName>,
	/// `None` means no effect manifest restriction (direct browser session).
	pub declared_effects: Option<DeclaredEffects>,
	pub run_id: Option<Uuid>,
	pub run_task_id: Option<Uuid>,
	pub duty_id: Option<Uuid>,
	pub script_tool_version: Option<String>,
	/// The running Script tool call this command belongs to.
	pub invocation_id: Option<Uuid>,
	/// The data flows approved now for the running tool version. The server
	/// loads them for each request; no token carries them.
	pub data_flows: Vec<ApprovedFlow>,
}

impl AppCallerScope {
	/// Direct dashboard browser session: unrestricted by declared effects or Placement.
	pub fn browser_session() -> Self {
		Self {
			caller_kind: AppCallerKind::BrowserSession,
			app_version_id: None,
			app: None,
			placement: None,
			placement_settings: Value::Object(serde_json::Map::new()),
			node: None,
			declared_effects: None,
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			data_flows: Vec::new(),
		}
	}

	/// Inline Router/Watcher code without a version: Records only (#1866 d6).
	pub fn inline_script(
		node: NodeName,
		run_id: Uuid,
		run_task_id: Option<Uuid>,
		duty_id: Option<Uuid>,
	) -> Self {
		Self {
			caller_kind: AppCallerKind::InlineScript,
			app_version_id: None,
			app: None,
			placement: None,
			placement_settings: Value::Object(serde_json::Map::new()),
			node: Some(node),
			declared_effects: Some(DeclaredEffects::new([DeclaredEffect::RecordsRead])),
			run_id: Some(run_id),
			run_task_id,
			duty_id,
			script_tool_version: None,
			invocation_id: None,
			data_flows: Vec::new(),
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

	/// Sending an event wakes Duties, and cancelling one stops what it would
	/// have woken, so both need the same effect (#1658 d45).
	pub fn require_events_emit(&self) -> Result<()> {
		if self.caller_kind == AppCallerKind::InlineScript {
			return Err(Error::Invalid(
				"inline scripts may not send or cancel events".into(),
			));
		}
		match &self.declared_effects {
			None => Ok(()),
			Some(effects) if effects.allows_events_emit() => Ok(()),
			Some(_) => Err(Error::Invalid(
				"declared effect 'events:emit' is required".into(),
			)),
		}
	}

	pub fn require_node(&self, node: &NodeName) -> Result<()> {
		if self.allows_node(node) {
			Ok(())
		} else {
			Err(Error::Invalid(format!(
				"node '{node}' is outside this caller's scope"
			)))
		}
	}

	pub fn allows_node(&self, node: &NodeName) -> bool {
		self.node.as_ref().is_none_or(|own| own == node)
			&& self
				.placement
				.as_ref()
				.is_none_or(|placement| placement.allows_node(node))
	}

	/// Whether this is the Run of a Script tool that a built-in app brought.
	/// Only the server that issues the token sets `app`, and only for those.
	fn of_builtin_app(&self) -> bool {
		self.caller_kind == AppCallerKind::ScriptRun && self.builtin_app().is_some()
	}

	/// The built-in app that asks, by its page or by a Script tool it brought.
	pub fn builtin_app(&self) -> Option<&EntityRef> {
		self.app
			.as_ref()
			.filter(|app| app.id.starts_with(crate::apps::BUILTIN_APP_PREFIX))
	/// Whether this caller may ask for `effect` data of `node`. A Script tool
	/// reads past its Run's Node only what an approved data flow names; where
	/// that may go is decided for every output. Everything a caller changes goes
	/// by [`Self::allows_node`] instead.
	pub fn reads_node(&self, node: &NodeName, effect: &DeclaredEffect) -> bool {
		self.allows_node(node) || self.has_flow(&FlowSource::Node(node.clone()), effect)
	}

	pub fn require_node_read(&self, node: &NodeName, effect: &DeclaredEffect) -> Result<()> {
		if self.reads_node(node, effect) {
			Ok(())
		} else {
			Err(Error::Invalid(format!(
				"node '{node}' is outside what this caller may read"
			)))
		}
	}

	/// Whether this caller sees only what belongs to one Node, and not the
	/// `effect` data of the Tenant itself.
	pub fn reads_one_node(&self, effect: &DeclaredEffect) -> bool {
		self.only_node().is_some() && !self.has_flow(&FlowSource::Tenant, effect)
	}

	fn has_flow(&self, source: &FlowSource, effect: &DeclaredEffect) -> bool {
		self.caller_kind == AppCallerKind::ScriptRun
			&& self
				.node
				.as_ref()
				.is_some_and(|own| super::flows::may_read(own, source, effect, &self.data_flows))
	}

	/// The one Node this caller acts in, when its scope names one.
	pub fn only_node(&self) -> Option<&NodeName> {
		self.node.as_ref().or(match &self.placement {
			Some(PlacementScope::Node { node, .. }) => Some(node),
			_ => None,
		})
	}

	/// An app calls only the Script tools it brings (#1657 d31). Every other
	/// caller is held by the tool's own approval instead.
	pub fn require_bundled_app(&self, bundled: Option<&EntityRef>) -> Result<()> {
		if self.caller_kind != AppCallerKind::ViewerToken
			|| (bundled.is_some() && self.app.as_ref() == bundled)
		{
			return Ok(());
		}
		Err(Error::Invalid(
			"an app may call only the Script tools it brings".into(),
		))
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
	pub app: Option<EntityRef>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub placement: Option<PlacementScope>,
	#[serde(default)]
	pub placement_settings: Value,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node: Option<NodeName>,
	pub declared_effects: DeclaredEffects,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub run_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub run_task_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub duty_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub script_tool_version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub invocation_id: Option<Uuid>,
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
			app: self.app,
			placement: self.placement,
			placement_settings: if self.placement_settings.is_null() {
				Value::Object(serde_json::Map::new())
			} else {
				self.placement_settings
			},
			node: self.node,
			declared_effects: Some(declared_effects),
			run_id: self.run_id,
			run_task_id: self.run_task_id,
			duty_id: self.duty_id,
			script_tool_version: self.script_tool_version,
			invocation_id: self.invocation_id,
			data_flows: Vec::new(),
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
