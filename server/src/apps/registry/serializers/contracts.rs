// Serializable contracts for registry.

pub use aidash_domain::model::{MediaRouteEvidence, ModelConfig, ReasoningEffort};

pub use aidash_domain::registry::{EntityRef, Entry};

pub use aidash_domain::registry::{Search, SkillFile};

pub use aidash_domain::registry::{AgentConfig, AgentPage};

pub use aidash_domain::registry::Package;

/// A single exported Playbook definition.
#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaybookFile {
	pub id: String,
	pub version: String,
	pub name: aidash_domain::registry::Localized,
	pub description: aidash_domain::registry::Localized,
	#[schemars(with = "aidash_domain::playbook::Playbook")]
	pub config: serde_json::Value,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct PlaybookRefusal {
	pub error: String,
	pub violations: Vec<aidash_domain::topology::Violation>,
}

/// The registered definition and the result of carrying each Node's approval.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct RegistryCreateResult {
	#[serde(flatten)]
	pub entry: Entry,
	pub carry_results: Vec<RegistrationCarryResult>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct RegistrationCarryResult {
	pub node: String,
	pub source_version: Option<String>,
	pub changed: Vec<String>,
	pub unapproved_dependencies: Vec<EntityRef>,
	pub carried: bool,
}

impl RegistryCreateResult {
	pub(crate) fn new(
		entry: Entry,
		results: Vec<aidash_application::authorization::catalog::carry_over::CarryResult>,
	) -> Self {
		Self {
			entry,
			carry_results: results
				.into_iter()
				.map(|item| RegistrationCarryResult {
					node: item.node.node.as_str().to_owned(),
					source_version: item.source_version,
					changed: item.changed,
					unapproved_dependencies: item.unapproved_dependencies,
					carried: item.carried,
				})
				.collect(),
		}
	}
}

/// One version in the Tenant's Registry with its approval state and history.
/// Discovery and execution see only approved versions; this view sees every
/// version the caller may read.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct RegistryVersion {
	pub entry: Entry,
	/// Whether the Tenant must approve it before use: every Tenant definition,
	/// and the Sandboxed, research and Decider built-ins.
	pub needs_approval: bool,
	/// Disclosure shown only when approving this exact Provider tool version.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub provider_warning: Option<String>,
	/// Revocation hints for the Reference files bound to this Source.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub reference_revocations: Vec<ReferenceRevocationHint>,
	pub approval: Option<VersionApproval>,
	pub history: Vec<ApprovalRecord>,
	/// The agent subject an approval created, for an agent version (ADR 0062),
	/// shown to subjects who may approve the version.
	pub subject: Option<AgentSubject>,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct ReferenceRevocationHint {
	pub reference_id: uuid::Uuid,
	pub path: String,
	pub may_revoke: bool,
	/// The current revision for an allowed revoke, omitted otherwise.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub revision: Option<i64>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ReferenceRevocationsQuery {
	/// The Node on which the Source is approved.
	pub node: aidash_domain::nodes::NodeName,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct AgentSubject {
	pub id: String,
	pub groups: std::collections::BTreeSet<String>,
	pub enabled: bool,
}
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct VersionApproval {
	pub carry_over: bool,
	pub scope: String,
	pub carried_from_version: Option<String>,
	pub carried_from_approver: Option<String>,
	pub enabled: bool,
	pub revision: i64,
	/// Who may use the version on this Node; absent means everyone the
	/// Tenant's policy allows (ADR 0095).
	pub restriction: Option<aidash_domain::identity::catalog::CatalogRestriction>,
}
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct ApprovalRecord {
	pub carry_over: bool,
	pub scope: String,
	pub carried_from_version: Option<String>,
	pub carried_from_approver: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub provider_warning_acknowledgment: Option<String>,
	pub revision: i64,
	pub enabled: bool,
	pub actor: String,
	pub created_at: chrono::DateTime<chrono::Utc>,
	/// The restriction this revision recorded.
	pub restriction: Option<aidash_domain::identity::catalog::CatalogRestriction>,
}
/// One page of the versions the caller may read, in id and version order.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct RegistryVersions {
	pub versions: Vec<RegistryVersion>,
	/// The offset of the next page, absent after the last one.
	pub next_offset: Option<u64>,
}
/// One page of the Tenant's Registry versions.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct VersionPage {
	/// The Node whose Catalog Approvals and Agent subjects the page reports.
	pub node: aidash_domain::nodes::NodeName,
	#[serde(default)]
	pub offset: u64,
}

/// Which MCP tool the registration form is about to register.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpToolHintRequest {
	pub endpoint: String,
	pub tool_name: String,
}
/// What an MCP server says about one of its own tools. It only prefills the
/// registration form; a definition version declares a Read-only operation
/// itself (ADR 0078).
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct McpToolHint {
	/// The tool's `annotations.readOnlyHint`, or null when the server gives none.
	pub read_only_hint: Option<bool>,
}
