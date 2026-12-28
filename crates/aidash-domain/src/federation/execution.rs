//! Pinned remote execution definitions, source grants and admission descriptions.
use crate::{
	Task,
	registry::{EntityRef, Entry},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Content-free reasons for refusal during remote execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
	CatalogApproval,
	Policy,
	PolicyAsk,
	NodeUseDenied,
	NodeUseAsk,
	NodeUnreachable,
	InvalidExecutor,
	SubnodeDelegation,
	InstallationInactive,
	ExecutorMismatch,
	DefinitionChanged,
	ReceiverRefused(ReceiverRefusal),
}

/// Only public builtin contract names may appear in a refusal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PublicTool(String);

impl PublicTool {
	pub fn new(operation: &str) -> Option<Self> {
		crate::tool::builtin_reach(operation).map(|_| Self(operation.to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for PublicTool {
	type Error = &'static str;

	fn try_from(operation: String) -> Result<Self, Self::Error> {
		crate::tool::builtin_reach(&operation)
			.map(|_| Self(operation))
			.ok_or("unknown public tool")
	}
}

impl From<PublicTool> for String {
	fn from(tool: PublicTool) -> Self {
		tool.0
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolListSide {
	Home,
	Receiver,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReceiverRefusal {
	ToolNeverRemote {
		#[serde(skip_serializing_if = "Option::is_none")]
		tool: Option<PublicTool>,
	},
	RequiredToolNotListed {
		tool: PublicTool,
		side: ToolListSide,
	},
	BindingInvalid,
	Unclassified,
}

impl ReceiverRefusal {
	pub fn code(&self) -> &'static str {
		match self {
			Self::ToolNeverRemote { .. } => "tool_never_remote",
			Self::RequiredToolNotListed { .. } => "required_tool_not_listed",
			Self::BindingInvalid => "binding_invalid",
			Self::Unclassified => "unclassified",
		}
	}
}

impl Refusal {
	/// Legacy refusals use a bare code. Structured refusals carry only their public fields.
	pub fn header(&self) -> String {
		match self {
			Self::ReceiverRefused(reason) => serde_json::to_string(reason),
			_ => serde_json::to_value(self)
				.map(|value| value.as_str().unwrap_or_default().to_owned()),
		}
		.expect("execution refusal serializes")
	}

	pub fn from_header(value: &str) -> Option<Self> {
		if value.starts_with('{') {
			serde_json::from_str(value).ok().map(Self::ReceiverRefused)
		} else {
			serde_json::from_value(serde_json::Value::String(value.to_owned())).ok()
		}
	}
}

impl std::fmt::Display for Refusal {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::CatalogApproval => {
				"the target Node has no Catalog Approval for the agent or its dependencies"
			}
			Self::Policy => {
				"the target Node's policy denies federation.execute or its execution dependencies"
			}
			Self::PolicyAsk => "the target Node requires authority approval for execution",
			Self::NodeUseDenied => "the target Node's policy denies node.use",
			Self::NodeUseAsk => "the target Node requires authority approval for node.use",
			Self::NodeUnreachable => "the target Node is unreachable",
			Self::InvalidExecutor => "the target Agent subject has an incompatible type",
			Self::SubnodeDelegation => {
				"Subnode members can delegate Tasks only to members of their own Subnode. Select a member on this Node"
			}
			Self::InstallationInactive => "the target Node has no active installation of the agent",
			Self::ExecutorMismatch => {
				"the target Node's agent does not match the one the task asked for"
			}
			Self::DefinitionChanged => {
				"a dependency of the agent changed on the target Node since it was inspected"
			}
			Self::ReceiverRefused(ReceiverRefusal::ToolNeverRemote { tool }) => {
				let tool = tool.as_ref().map_or("a tool", PublicTool::as_str);
				return write!(
					f,
					"the receiving Node cannot run {tool}, which this Agent uses, remotely"
				);
			}
			Self::ReceiverRefused(ReceiverRefusal::RequiredToolNotListed { tool, side }) => {
				let list = match side {
					ToolListSide::Home => "the Home's Federation Tool Request",
					ToolListSide::Receiver => "the receiving Node's Federation Tool Allowance",
				};
				return write!(
					f,
					"{}, which this Agent needs, is not in {list}",
					tool.as_str()
				);
			}
			Self::ReceiverRefused(ReceiverRefusal::BindingInvalid) => {
				"the receiving Node did not accept this Agent's configuration"
			}
			Self::ReceiverRefused(ReceiverRefusal::Unclassified) => {
				"the receiving Node refused without a reason"
			}
		})
	}
}

impl Refusal {
	/// Reconstruct a closed [`Refusal`] from its exact [`Display`] text.
	pub fn from_display(value: &str) -> Option<Self> {
		const UNIT_VARIANTS: &[Refusal] = &[
			Refusal::CatalogApproval,
			Refusal::Policy,
			Refusal::PolicyAsk,
			Refusal::NodeUseDenied,
			Refusal::NodeUseAsk,
			Refusal::NodeUnreachable,
			Refusal::InvalidExecutor,
			Refusal::SubnodeDelegation,
			Refusal::InstallationInactive,
			Refusal::ExecutorMismatch,
			Refusal::DefinitionChanged,
			Refusal::ReceiverRefused(ReceiverRefusal::BindingInvalid),
			Refusal::ReceiverRefused(ReceiverRefusal::Unclassified),
		];
		for candidate in UNIT_VARIANTS {
			if candidate.to_string() == value {
				return Some(candidate.clone());
			}
		}
		if let Some(rest) = value.strip_prefix("the receiving Node cannot run ")
			&& let Some(raw_tool) = rest.strip_suffix(", which this Agent uses, remotely")
		{
			if raw_tool == "a tool" {
				return Some(Self::ReceiverRefused(ReceiverRefusal::ToolNeverRemote {
					tool: None,
				}));
			}
			return PublicTool::new(raw_tool).map(|tool| {
				Self::ReceiverRefused(ReceiverRefusal::ToolNeverRemote { tool: Some(tool) })
			});
		}
		if let Some((raw_tool, side)) = value
			.strip_suffix(", which this Agent needs, is not in the Home's Federation Tool Request")
			.map(|tool| (tool, ToolListSide::Home))
			.or_else(|| {
				value
					.strip_suffix(
						", which this Agent needs, is not in the receiving Node's Federation Tool Allowance",
					)
					.map(|tool| (tool, ToolListSide::Receiver))
			}) {
			return PublicTool::new(raw_tool).map(|tool| {
				Self::ReceiverRefused(ReceiverRefusal::RequiredToolNotListed { tool, side })
			});
		}
		None
	}
}

/// Which post-admission step failed after the target Node admitted a delegated Task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnrecordedDelegationStep {
	AdmissionMismatch,
	RecordFailed,
	ActivationFailed,
	ActivationUnanswered,
	ActivationMismatch,
}

impl UnrecordedDelegationStep {
	pub const fn message(self) -> &'static str {
		match self {
			Self::AdmissionMismatch => {
				"the target Node admitted the task, but its admission did not match this request"
			}
			Self::RecordFailed => {
				"the target Node admitted the task, but this Node could not record the admission"
			}
			Self::ActivationFailed => "the target Node admitted the task, but did not activate it",
			Self::ActivationUnanswered => {
				"the target Node admitted the task, and this Node could not confirm whether it activated it"
			}
			Self::ActivationMismatch => {
				"the target Node activated the task, but its activation did not match this request"
			}
		}
	}

	pub fn words(self, target_refusal: Option<&Refusal>) -> String {
		match target_refusal {
			Some(reason) => format!("{}: {reason}", self.message()),
			None => self.message().to_owned(),
		}
	}

	/// Classify post-admission failure text into a closed step without echoing
	/// arbitrary peer or internal strings across Federation (ADR 0258).
	pub fn from_words(words: &str) -> (Self, Option<Refusal>) {
		for step in [
			Self::AdmissionMismatch,
			Self::RecordFailed,
			Self::ActivationFailed,
			Self::ActivationUnanswered,
			Self::ActivationMismatch,
		] {
			if words == step.message() {
				return (step, None);
			}
			if let Some(suffix) = words
				.strip_prefix(step.message())
				.and_then(|rest| rest.strip_prefix(": "))
			{
				return (step, Refusal::from_display(suffix));
			}
		}
		(Self::RecordFailed, None)
	}
}

/// Closed, content-free wire representation of a Home delegation refusal or
/// uncertain outcome returned to a Remote Grant worker (ADR 0258, #2199).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteDelegationRefusal {
	NotVisible,
	OriginDiffers,
	DelegatedUnderOtherAuthority,
	TargetRefused {
		reason: Refusal,
	},
	AdmissionUnanswered {
		task: Uuid,
	},
	DelegationUnrecorded {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		task: Option<Uuid>,
		step: UnrecordedDelegationStep,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		target_refusal: Option<Refusal>,
	},
}

impl RemoteDelegationRefusal {
	pub fn from_task_refusal(refusal: &crate::coordination::task::TaskRefusal) -> Option<Self> {
		use crate::coordination::task::TaskRefusal;
		match refusal {
			TaskRefusal::NotVisible => Some(Self::NotVisible),
			TaskRefusal::OriginDiffers => Some(Self::OriginDiffers),
			TaskRefusal::DelegatedUnderOtherAuthority => Some(Self::DelegatedUnderOtherAuthority),
			// Older workers accept only the original closed set. The Home
			// retains the precise cause in the surrounding tool refusal code.
			TaskRefusal::RemoteGoalPinned => Some(Self::TargetRefused {
				reason: Refusal::ReceiverRefused(ReceiverRefusal::Unclassified),
			}),
			TaskRefusal::TargetRefused(reason) => Some(Self::TargetRefused {
				reason: reason.clone(),
			}),
			TaskRefusal::AdmissionUnanswered { task } => {
				Some(Self::AdmissionUnanswered { task: *task })
			}
			TaskRefusal::DelegationUnrecorded { task, words } => {
				let (step, target_refusal) = UnrecordedDelegationStep::from_words(words);
				Some(Self::DelegationUnrecorded {
					task: *task,
					step,
					target_refusal,
				})
			}
			TaskRefusal::OwnTaskUnreadable { .. }
			| TaskRefusal::DelegationTargetNotMember
			| TaskRefusal::NoMemberMatches => None,
		}
	}

	pub fn into_task_refusal(self) -> crate::coordination::task::TaskRefusal {
		use crate::coordination::task::TaskRefusal;
		match self {
			Self::NotVisible => TaskRefusal::NotVisible,
			Self::OriginDiffers => TaskRefusal::OriginDiffers,
			Self::DelegatedUnderOtherAuthority => TaskRefusal::DelegatedUnderOtherAuthority,
			Self::TargetRefused { reason } => TaskRefusal::TargetRefused(reason),
			Self::AdmissionUnanswered { task } => TaskRefusal::AdmissionUnanswered { task },
			Self::DelegationUnrecorded {
				task,
				step,
				target_refusal,
			} => TaskRefusal::DelegationUnrecorded {
				task,
				words: step.words(target_refusal.as_ref()),
			},
		}
	}
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Definition {
	pub entry: EntityRef,
	pub kind: String,
	pub digest: String,
	pub metadata: Entry,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inspection {
	/// The Task selection attested by the receiver, also when the Agent fixes its own model.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_model: Option<crate::TaskModel>,
	pub binding_snapshot: crate::registry::bindings::BindingSnapshot,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub generation: Option<serde_json::Value>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub lineage: Vec<crate::generation::remote::Ancestor>,
	pub node_id: String,
	pub authority_digest: String,
	pub agent: Entry,
	pub definitions: Vec<Definition>,
	#[serde(default, skip_serializing_if = "zero")]
	pub semantic_memory: u32,
}

fn zero(value: &u32) -> bool {
	*value == 0
}

/// A registered model the receiving Node permits this requester and agent to use.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskModelOption {
	pub model: EntityRef,
	pub name: crate::registry::Localized,
	pub openrouter_model_id: String,
	pub pricing: Option<crate::catalog::Pricing>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskModelOptionsInput {
	pub node_id: String,
	pub agent: EntityRef,
}

/// Read-only selection preview. Grant preparation rechecks the current closure.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentInspectionInput {
	#[serde(default)]
	pub task_model: Option<crate::TaskModel>,
	pub node_id: String,
	pub agent: EntityRef,
}
#[derive(Serialize, JsonSchema)]
pub struct AgentMemoryRequirements {
	pub native_required: bool,
	pub memory_available: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrepareInput {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_model: Option<crate::TaskModel>,
	/// Caller-supplied idempotency key. Reuse requires identical authority and definitions.
	pub id: Uuid,
	pub node_id: String,
	pub agent: EntityRef,
	pub ttl_seconds: i64,
	#[serde(default)]
	pub semantic: crate::semantic::remote::Request,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct Prepared {
	pub id: Uuid,
	pub task_id: Uuid,
	pub node_id: String,
	pub agent: EntityRef,
	pub expires_at: DateTime<Utc>,
	pub revoked: bool,
	pub semantic: crate::semantic::remote::Binding,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Description {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node_handoff: Option<node_handoff::NodeHandoff>,
	pub grant_id: Uuid,
	pub source_node: String,
	pub target_node: String,
	pub source_tenant: String,
	pub source_subject: String,
	pub task: Task,
	pub inspection: Inspection,
	pub expires_at: DateTime<Utc>,
	#[serde(
		default,
		skip_serializing_if = "crate::semantic::remote::Binding::disabled"
	)]
	pub semantic: crate::semantic::remote::Binding,
	/// What the Home asks the receiving Node to let this grant's Runs use (ADR 0139),
	/// as one RFC 9396 entry. Empty when the lists do not apply, as for a receiver of
	/// the Home's own Tenant.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub authorization_details: Vec<super::tool_lists::ToolAuthorizationDetail>,
}

/// The Home's reply to a describe request: the Description a receiver pins at
/// admission, plus the current digest of the Thread's semantic corpus (#191).
///
/// The digest rides beside the Description, not inside it. Admission and every
/// refresh compare the whole Description with the pinned copy, and the corpus
/// changes whenever a Home entry does. It is flattened into the same object.
#[derive(Clone, Serialize)]
pub struct Described {
	#[serde(flatten)]
	pub description: Description,
	/// Absent when the grant carries no Home semantic access.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub corpus_digest: Option<String>,
}
impl Described {
	/// A reply without a digest is valid: the grant carries no Home semantic access.
	pub fn from_value(mut value: serde_json::Value) -> serde_json::Result<Self> {
		let corpus_digest = value
			.as_object_mut()
			.and_then(|fields| fields.remove("corpus_digest"))
			.map(serde_json::from_value)
			.transpose()?;
		Ok(Self {
			description: serde_json::from_value(value)?,
			corpus_digest,
		})
	}
}

impl Inspection {
	/// This fresh inspection naming the built-in Memory by the bytes `saved` pins
	/// (ADR 0202) and narrowly reconciling the migration-0138 deferred exposure
	/// upgrade (`capability_describe`/`capability_load` `1.1.0 -> 1.0.0`, retired
	/// canonical `capability_unload@1.0.0`, and exact 0138 Agent rewrite, ADR 0272).
	/// Every other difference stays, including any altered/revoked real tool or
	/// tampered builtin metadata.
	pub fn pinned_by(mut self, saved: &Self) -> Self {
		use crate::registry::{bindings::memory_defaults::as_pinned, rules::digest};
		self.agent = as_pinned(self.agent, &saved.agent);
		let align = |current: &mut Entry, current_digest: &mut String, saved: &Entry| {
			if current == saved {
				return;
			}
			let pinned = as_pinned(current.clone(), saved);
			if pinned != *current {
				// The digest follows the definition; a saved one that disagrees stays a difference.
				*current_digest = digest(&serde_json::json!(pinned));
				*current = pinned;
			}
		};
		let snapshot = &saved.binding_snapshot;
		for current in &mut self.binding_snapshot.definitions {
			let saved = snapshot
				.definitions
				.iter()
				.find(|saved| saved.identity == current.identity);
			if let Some(saved) = saved {
				align(
					&mut current.definition,
					&mut current.digest,
					&saved.definition,
				);
			}
		}
		for current in &mut self.binding_snapshot.bindings {
			let saved = snapshot
				.bindings
				.iter()
				.find(|saved| saved.identity == current.identity);
			if let Some(saved) = saved {
				align(
					&mut current.definition,
					&mut current.digest,
					&saved.definition,
				);
			}
		}
		for current in &mut self.definitions {
			let saved = saved
				.definitions
				.iter()
				.find(|saved| saved.entry == current.entry);
			if let Some(saved) = saved {
				align(&mut current.metadata, &mut current.digest, &saved.metadata);
			}
		}
		self.reconcile_exposure_tools(saved);
		self
	}

	/// Restores the exposure tools a continuing grant was saved with, when the receiver only
	/// differs by their exact built-in upgrades: migration 0138 (ADR 0272) and the optional
	/// `digest` (#1856).
	fn reconcile_exposure_tools(&mut self, saved: &Self) {
		use crate::registry::{
			bindings::{
				AgentBindings, BindingOrigin, EXPOSURE_TOOLS, QualifiedRef, SKILL_ASSET_READ,
				canonical_exposure_entry, is_retired_capability_unload_pinned,
				retired_capability_unload_contract_digest,
			},
			rules::digest,
		};
		if self.binding_snapshot.agent != saved.binding_snapshot.agent
			|| saved.binding_snapshot.validate().is_err()
		{
			return;
		}
		if !AgentBindings::from_stored(saved.agent.config.clone())
			.is_ok_and(|config| config.exposure_policy().is_ok_and(|p| p.is_deferred()))
		{
			return;
		}
		let node = self.binding_snapshot.agent.registry_deployment.clone();
		let has_active_exposure = |id: &str| {
			self.binding_snapshot.bindings.iter().any(|binding| {
				binding.identity.registry_deployment == node
					&& binding.identity.id == id
					&& binding.excluded_reason.is_none()
			})
		};
		if !has_active_exposure("aidash.capability_search")
			|| !has_active_exposure("aidash.capability_describe")
			|| !has_active_exposure("aidash.capability_load")
		{
			return;
		}

		let mut changed = false;
		// Migration 0138 cleared the saved normalization of the Agents it rewrote, so the
		// receiver now binds them at today's exposure tools, whichever release saved the grant.
		for operation in EXPOSURE_TOOLS.iter().copied().chain([SKILL_ASSET_READ]) {
			let id = format!("aidash.{operation}");
			let bound = |inspection: &Self| {
				inspection
					.binding_snapshot
					.bindings
					.iter()
					.position(|b| b.identity.registry_deployment == node && b.identity.id == id)
			};
			let (Some(fresh_bind_i), Some(saved_bind_i)) = (bound(self), bound(saved)) else {
				continue;
			};
			let fresh_bind = &self.binding_snapshot.bindings[fresh_bind_i];
			let saved_bind = &saved.binding_snapshot.bindings[saved_bind_i];
			let (fresh_id, saved_id) = (&fresh_bind.identity, &saved_bind.identity);
			// Only an upgrade reconciles; a receiver older than the grant stays different.
			let (Ok(fresh_version), Ok(saved_version)) = (
				semver::Version::parse(&fresh_id.version),
				semver::Version::parse(&saved_id.version),
			) else {
				continue;
			};
			if fresh_version <= saved_version {
				continue;
			}
			let (Some(fresh_canon), Some(saved_canon)) = (
				canonical_exposure_entry(&node, operation, &fresh_id.version),
				canonical_exposure_entry(&node, operation, &saved_id.version),
			) else {
				continue;
			};
			let fresh_digest = digest(&serde_json::json!(fresh_canon));
			let saved_digest = digest(&serde_json::json!(saved_canon));
			let (Some(fresh_def_i), Some(saved_def), Some(fresh_top_i), Some(saved_top)) = (
				self.binding_snapshot
					.definitions
					.iter()
					.position(|d| d.identity == *fresh_id),
				saved
					.binding_snapshot
					.definitions
					.iter()
					.find(|d| d.identity == *saved_id),
				self.definitions
					.iter()
					.position(|d| d.entry == fresh_id.local()),
				saved
					.definitions
					.iter()
					.find(|d| d.entry == saved_id.local()),
			) else {
				continue;
			};
			let Ok(descriptor) = crate::tool::providers::core_descriptor(&node, operation) else {
				continue;
			};
			let (Ok(fresh_contract), Ok(saved_contract)) = (
				descriptor
					.declared_contract(fresh_id.clone())
					.and_then(|c| c.digest()),
				descriptor
					.declared_contract(saved_id.clone())
					.and_then(|c| c.digest()),
			) else {
				continue;
			};
			let fresh_def = &self.binding_snapshot.definitions[fresh_def_i];
			let fresh_top = &self.definitions[fresh_top_i];
			let exact_canonical = fresh_def.definition == fresh_canon
				&& fresh_def.digest == fresh_digest
				&& saved_def.definition == saved_canon
				&& saved_def.digest == saved_digest
				&& fresh_top.kind == "tool"
				&& fresh_top.metadata == fresh_canon
				&& fresh_top.digest == fresh_digest
				&& saved_top.kind == "tool"
				&& saved_top.metadata == saved_canon
				&& saved_top.digest == saved_digest
				&& fresh_bind.definition == fresh_canon
				&& fresh_bind.digest == fresh_digest
				&& saved_bind.definition == saved_canon
				&& saved_bind.digest == saved_digest
				&& fresh_bind.origin == saved_bind.origin
				&& fresh_bind.alias == saved_bind.alias
				&& fresh_bind.narrow == saved_bind.narrow
				&& fresh_bind.provider_contract_digest.as_deref() == Some(fresh_contract.as_str())
				&& saved_bind.provider_contract_digest.as_deref() == Some(saved_contract.as_str())
				&& fresh_bind.provider_implementation == saved_bind.provider_implementation
				&& fresh_bind.excluded_reason == saved_bind.excluded_reason
				&& fresh_bind.installation == saved_bind.installation;
			if exact_canonical {
				self.binding_snapshot.definitions[fresh_def_i] = saved_def.clone();
				self.binding_snapshot.bindings[fresh_bind_i] = saved_bind.clone();
				self.definitions[fresh_top_i] = saved_top.clone();
				changed = true;
			}
		}

		let unload_id = QualifiedRef {
			registry_deployment: node.clone(),
			id: "aidash.capability_unload".into(),
			version: "1.0.0".into(),
		};
		let fresh_lacks_unload = !self
			.binding_snapshot
			.definitions
			.iter()
			.any(|d| d.identity.id == "aidash.capability_unload")
			&& !self
				.binding_snapshot
				.bindings
				.iter()
				.any(|b| b.identity.id == "aidash.capability_unload")
			&& !self
				.definitions
				.iter()
				.any(|d| d.entry.id == "aidash.capability_unload");
		if fresh_lacks_unload
			&& let (Some(saved_def), Some(saved_bind), Some(saved_top)) = (
				saved
					.binding_snapshot
					.definitions
					.iter()
					.find(|d| d.identity == unload_id),
				saved
					.binding_snapshot
					.bindings
					.iter()
					.find(|b| b.identity == unload_id),
				saved
					.definitions
					.iter()
					.find(|d| d.entry == unload_id.local()),
			) {
			let unload_contract_digest = retired_capability_unload_contract_digest(&node);
			let exact_unload =
				is_retired_capability_unload_pinned(&saved_def.definition, &saved_def.digest)
					&& saved_bind.origin == BindingOrigin::Required
					&& saved_bind.excluded_reason.is_none()
					&& saved_bind.installation.is_none()
					&& is_retired_capability_unload_pinned(
						&saved_bind.definition,
						&saved_bind.digest,
					) && saved_bind.digest == saved_def.digest
					&& saved_bind.provider_contract_digest.as_deref()
						== Some(unload_contract_digest.as_str())
					&& saved_top.kind == "tool"
					&& is_retired_capability_unload_pinned(&saved_top.metadata, &saved_top.digest)
					&& saved_top.digest == saved_def.digest;
			if exact_unload {
				self.binding_snapshot.definitions.push(saved_def.clone());
				self.binding_snapshot.bindings.push(saved_bind.clone());
				self.definitions.push(saved_top.clone());
				changed = true;
			}
		}

		if changed {
			self.binding_snapshot
				.definitions
				.sort_by(|a, b| a.identity.cmp(&b.identity));
			self.binding_snapshot
				.bindings
				.sort_by(|a, b| a.identity.cmp(&b.identity));
			self.definitions.sort_by(|a, b| {
				(&a.entry.id, &a.entry.version).cmp(&(&b.entry.id, &b.entry.version))
			});
		}
	}
	pub fn satisfies(&self, pinned: &Self) -> bool {
		self.task_model == pinned.task_model
			&& self.binding_snapshot == pinned.binding_snapshot
			&& self.generation == pinned.generation
			&& self.lineage == pinned.lineage
			&& self.node_id == pinned.node_id
			&& self.authority_digest == pinned.authority_digest
			&& self.agent == pinned.agent
			&& self.definitions == pinned.definitions
			&& (pinned.semantic_memory == 0 || self.semantic_memory == pinned.semantic_memory)
	}
}

#[cfg(test)]
mod tests;

pub mod admission;
pub mod node_handoff;

pub mod home;

pub mod settlement;
