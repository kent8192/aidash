//! Native Hindsight contracts. Memory content is a typed unit, never an arbitrary JSON bank.
//!
//! The upstream MIT notice is in `third_party/hindsight/LICENSE`; see `THIRD_PARTY_NOTICES.md`.
use crate::{Error, Result, registry::EntityRef};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod closing;
pub mod consolidation;
pub mod decay;
pub mod documents;
pub mod dreaming;
pub mod edit;
pub mod enrollment;
pub mod ere;
pub mod extraction;
pub mod graph;
pub mod impact;
pub mod journal_coverage;
pub mod l0;
pub mod learning_roles;
pub mod lookup;
pub mod promotion;
pub mod recall;
pub mod reconciliation;
pub mod recovery;
pub mod synthesis;
pub mod tacit;

/// Only an available, successful Tool result can support a memory fact.
pub fn citable_tool_result(result: &serde_json::Value) -> bool {
	use crate::context::ContextEvent;
	use serde_json::Value;
	!result.is_null()
		&& result.get("error").is_none_or(Value::is_null)
		// MCP exposes failures as data, so the invocation itself can be completed.
		&& result.get("is_error").and_then(Value::as_bool) != Some(true)
		&& result.get("isError").and_then(Value::as_bool) != Some(true)
		&& !ContextEvent::is_elided_result(result)
		&& !ContextEvent::is_withheld_result(result)
}

/// Where built-in memory may be recalled across Runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SharingScope {
	Thread,
	#[default]
	TenantAgent,
}
impl SharingScope {
	pub fn permits(self, same_tenant: bool, same_thread: bool, same_agent: bool) -> bool {
		same_tenant && (same_thread || self == Self::TenantAgent && same_agent)
	}
}

/// Audience of a Built-in Memory fact after proving live access to its Thread.
#[derive(Debug, Clone, Copy)]
pub struct RecallAudience {
	pub scope: SharingScope,
	pub same_thread: bool,
	/// The Tenant explicitly selected Agent sharing and the Run is at the
	/// same Home as the source, the boundary in force before decision 38.
	pub legacy_agent_sharing: bool,
	pub duty: Option<Uuid>,
}
impl RecallAudience {
	pub fn admits_legacy(self) -> bool {
		self.same_thread || (self.scope == SharingScope::TenantAgent && self.legacy_agent_sharing)
	}
	pub fn permits(
		self,
		request_scoped: bool,
		same_agent: bool,
		source_duty: Option<Uuid>,
	) -> bool {
		// A fact in the requester's own Thread is one the requester may read,
		// whatever the Tenant's sharing scope says.
		if self.same_thread {
			return true;
		}
		// A Duty's facts belong to the Duty across all of its Threads.
		if let Some(duty) = source_duty {
			return self.duty == Some(duty);
		}
		if self.scope == SharingScope::Thread {
			return false;
		}
		if !request_scoped {
			return self.legacy_agent_sharing && same_agent;
		}
		self.scope.permits(true, false, same_agent)
	}
	/// A fact in a Node's shared bank (ADR 0196) reaches every Agent on the
	/// Node whatever the scope, but one from a Duty's Run stays with that Duty
	/// across all of its Threads (ADR 0173), as in [`Self::permits`].
	pub fn permits_node_shared(self, source_duty: Option<Uuid>) -> bool {
		self.same_thread || source_duty.is_none_or(|duty| self.duty == Some(duty))
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub context_source: Option<crate::context::source::SourceDeclaration>,
	pub engine: EngineKind,
	pub policy: Policy,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
	HindsightRust,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub context_source: Option<crate::context::source::SourceDeclaration>,
	pub scope: SourceScope,
	pub memory: EntityRef,
	pub max_tokens: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceScope {
	Participant,
	/// Stored Source configurations say `workspace` before #1008.
	#[serde(alias = "workspace")]
	Thread,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "provider", rename_all = "snake_case", deny_unknown_fields)]
pub enum RerankerConfig {
	Model {
		model: EntityRef,
	},
	/// Explicitly registered RRF passthrough, never a transport failure fallback.
	Rrf,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "provider", rename_all = "snake_case", deny_unknown_fields)]
pub enum TokenizerConfig {
	/// Conservative UTF-8 upper bound; the entire serialized envelope is counted.
	Utf8UpperBound,
}

/// Selects the calling Agent's model or an explicitly registered role model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(from = "RoleModelWire", into = "RoleModelWire")]
#[schemars(with = "RoleModelWire")]
pub enum RoleModel {
	Entry(EntityRef),
	AgentModel,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
enum RoleModelWire {
	Entry(EntityRef),
	Named(RoleModelName),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum RoleModelName {
	AgentModel,
}

impl From<RoleModelWire> for RoleModel {
	fn from(value: RoleModelWire) -> Self {
		match value {
			RoleModelWire::Entry(entry) => Self::Entry(entry),
			RoleModelWire::Named(RoleModelName::AgentModel) => Self::AgentModel,
		}
	}
}
impl From<RoleModel> for RoleModelWire {
	fn from(value: RoleModel) -> Self {
		match value {
			RoleModel::Entry(entry) => Self::Entry(entry),
			RoleModel::AgentModel => Self::Named(RoleModelName::AgentModel),
		}
	}
}
impl RoleModel {
	pub fn validate(&self) -> Result<()> {
		if let Self::Entry(entry) = self
			&& (entry.id.trim().is_empty() || entry.version.trim().is_empty())
		{
			return Err(Error::Invalid(
				"memory model role requires a pinned entry".into(),
			));
		}
		Ok(())
	}
}

/// Issued by the Home authority for a participant, independently of a definition version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bank {
	pub home: String,
	pub tenant: String,
	// Stored evidence and the pinned memory tool declarations name the
	// Thread `workspace`, as the Workspace was called before #1008.
	#[serde(rename = "workspace")]
	pub thread: Uuid,
	/// `None` is the explicitly published Workspace bank.
	pub participant: Option<Uuid>,
}
impl Bank {
	pub fn validate(&self) -> Result<()> {
		if self.home.trim().is_empty()
			|| self.tenant.trim().is_empty()
			|| self.thread.is_nil()
			|| self.participant.is_some_and(|id| id.is_nil())
		{
			return Err(Error::Invalid("invalid memory bank identity".into()));
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Binding {
	pub bank: Bank,
	pub participant_revision: i64,
	pub agent: EntityRef,
	pub provider: EntityRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
	World,
	Experience,
	Observation,
	MentalModel,
}
impl Kind {
	pub fn derived(self) -> bool {
		matches!(self, Self::Observation | Self::MentalModel)
	}
}

/// Verification is separate from admission and model confidence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
	#[default]
	Unverified,
	/// Automatically recorded with provenance, without an assertion of truth.
	Recorded,
	Supported,
	Contradicted,
	/// Only a host-confirmed human amendment can confer this state.
	Verified,
}

/// Writable verification vocabulary. Use this type at model input boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelVerification {
	Unverified,
	Recorded,
	Supported,
	Contradicted,
}

impl From<ModelVerification> for Verification {
	fn from(value: ModelVerification) -> Self {
		match value {
			ModelVerification::Unverified => Self::Unverified,
			ModelVerification::Recorded => Self::Recorded,
			ModelVerification::Supported => Self::Supported,
			ModelVerification::Contradicted => Self::Contradicted,
		}
	}
}

impl Verification {
	pub fn is_host_only(self) -> bool {
		self == Self::Verified
	}

	fn from_model<'de, D: serde::Deserializer<'de>>(
		input: D,
	) -> std::result::Result<Self, D::Error> {
		ModelVerification::deserialize(input).map(Into::into)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Learning {
	Fact,
	Preference,
	Procedure,
	Failure,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Evidence {
	/// Exact selected disclosure grant; source lineage is resolved at the Home.
	Publication {
		id: Uuid,
		revision: i64,
	},
	Unit {
		bank: Bank,
		id: Uuid,
		revision: i64,
	},
	Message {
		id: Uuid,
		revision: i64,
		digest: String,
	},
	/// A Task's published Completion Message and its canonical outcome.
	Deliverable {
		id: Uuid,
		revision: i64,
		digest: String,
	},
	/// A person's response to a Run's approval, confirmation or feedback request.
	HumanResponse {
		id: Uuid,
		run_id: Uuid,
		revision: i64,
		digest: String,
	},
	/// A completed read-only invocation through an explicitly selected OAuth scope.
	ExternalCall {
		run_id: Uuid,
		key: String,
		scope: enrollment::ExternalScope,
		digest: String,
	},
	DriveFile {
		file: crate::drive::FileEvidence,
	},
	Run {
		id: Uuid,
		revision: i64,
		digest: String,
	},
	/// Inclusive positions in the originating Run's Context Journal.
	JournalRange {
		run_id: Uuid,
		from_seq: u64,
		through_seq: u64,
	},
}

impl Evidence {
	/// The Run a source came from. A fact citing a Duty's Run stays with that
	/// Duty (ADR 0173), even in a Node's shared bank.
	pub fn run_id(&self) -> Option<Uuid> {
		match self {
			Self::JournalRange { run_id, .. }
			| Self::HumanResponse { run_id, .. }
			| Self::ExternalCall { run_id, .. } => Some(*run_id),
			Self::Run { id, .. } => Some(*id),
			Self::Publication { .. }
			| Self::Unit { .. }
			| Self::Message { .. }
			| Self::Deliverable { .. }
			| Self::DriveFile { .. } => None,
		}
	}
	/// A source outside every Thread. Other sources are in the Thread whose
	/// bank holds the fact, which the requester must be able to read (ADR
	/// 0173). A Drive file's own access decides instead (ADR 0196). A Unit
	/// stands for its own sources.
	pub fn threadless(&self) -> bool {
		match self {
			Self::DriveFile { .. } => true,
			Self::Publication { .. }
			| Self::Unit { .. }
			| Self::Message { .. }
			| Self::Deliverable { .. }
			| Self::HumanResponse { .. }
			| Self::ExternalCall { .. }
			| Self::Run { .. }
			| Self::JournalRange { .. } => false,
		}
	}
	pub fn is_versioned_learning_source(&self) -> bool {
		matches!(
			self,
			Self::Message { .. }
				| Self::Deliverable { .. }
				| Self::HumanResponse { .. }
				| Self::ExternalCall { .. }
				| Self::DriveFile { .. }
		)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Entity {
	pub name: String,
	pub category: String,
	/// Explicit source/model-resolved names, including cross-language aliases.
	#[serde(default)]
	pub aliases: Vec<String>,
}

/// An [`Entity`] as an extraction model writes it. Its names may repeat or be
/// blank, which stored content forbids; [`Entity::canonicalize_batch`] turns
/// it into stored entities. The wire format is that of [`Entity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawEntity {
	pub name: String,
	pub category: String,
	#[serde(default)]
	pub aliases: Vec<String>,
}

/// What canonicalization changed, as counts only: names are Tenant memory and
/// must not reach a log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntityCanonicalizationCounts {
	/// Entities without a name or category.
	pub dropped_empty_entities: usize,
	pub dropped_empty_aliases: usize,
	/// Aliases equal to the entity's name or to an earlier alias.
	pub deduped_aliases: usize,
	/// Entities and aliases beyond the declared bound.
	pub truncated_entities: usize,
	pub truncated_aliases: usize,
}
impl EntityCanonicalizationCounts {
	pub fn is_empty(&self) -> bool {
		*self == Self::default()
	}
	/// Whether a usable name was lost to a bound, not only a redundant one.
	pub fn has_truncation(&self) -> bool {
		self.truncated_entities > 0 || self.truncated_aliases > 0
	}
	pub fn merge(&mut self, other: Self) {
		self.dropped_empty_entities += other.dropped_empty_entities;
		self.dropped_empty_aliases += other.dropped_empty_aliases;
		self.deduped_aliases += other.deduped_aliases;
		self.truncated_entities += other.truncated_entities;
		self.truncated_aliases += other.truncated_aliases;
	}
}

fn collapse_whitespace(text: &str) -> String {
	text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Entity {
	/// Unicode letters are retained; equality does not depend on an English tokenizer.
	fn normalized_name(name: &str) -> String {
		collapse_whitespace(name).to_lowercase()
	}
	fn key_of(&self, name: &str) -> String {
		format!(
			"{}:{}",
			self.category.trim().to_lowercase(),
			Self::normalized_name(name)
		)
	}
	pub fn key(&self) -> String {
		self.key_of(&self.name)
	}
	pub fn keys(&self) -> std::collections::BTreeSet<String> {
		std::iter::once(&self.name)
			.chain(&self.aliases)
			.map(|name| self.key_of(name))
			.collect()
	}

	/// Repair the entities of one extracted fact so that redundant names do
	/// not cost the fact (#2143). Whitespace is collapsed, blank entities and
	/// aliases are skipped, and an alias that [`Self::keys`] cannot tell from
	/// the name or an earlier alias is removed. Both bounds apply to what is
	/// left. The first spelling is kept, and distinct entities are never merged.
	pub fn canonicalize_batch(
		raw: Vec<RawEntity>,
		max_entities: usize,
	) -> (Vec<Self>, EntityCanonicalizationCounts) {
		let mut counts = EntityCanonicalizationCounts::default();
		let mut entities = Vec::with_capacity(raw.len());
		for entity in raw {
			let name = collapse_whitespace(&entity.name);
			let category = collapse_whitespace(&entity.category);
			if name.is_empty() || category.is_empty() {
				counts.dropped_empty_entities += 1;
				continue;
			}
			// One entity has one category, so its keys differ only by name.
			let mut seen = std::collections::BTreeSet::from([Self::normalized_name(&name)]);
			let mut aliases = Vec::with_capacity(entity.aliases.len());
			for alias in entity.aliases {
				let alias = collapse_whitespace(&alias);
				if alias.is_empty() {
					counts.dropped_empty_aliases += 1;
				} else if !seen.insert(Self::normalized_name(&alias)) {
					counts.deduped_aliases += 1;
				} else {
					aliases.push(alias);
				}
			}
			counts.truncated_aliases += aliases.len().saturating_sub(max_entities);
			aliases.truncate(max_entities);
			entities.push(Self {
				name,
				category,
				aliases,
			});
		}
		counts.truncated_entities += entities.len().saturating_sub(max_entities);
		entities.truncate(max_entities);
		(entities, counts)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
	Entity,
	Semantic,
	Temporal,
	Causes,
	CausedBy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Link {
	pub target: Uuid,
	pub revision: i64,
	pub kind: LinkKind,
	pub weight: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TimeRange {
	pub start: DateTime<Utc>,
	pub end: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Content {
	/// A recurring question, retained independently of the current generated answer.
	#[serde(default)]
	pub mental_model: Option<MentalModel>,
	pub text: String,
	pub kind: Kind,
	pub learning: Learning,
	#[serde(default, deserialize_with = "Verification::from_model")]
	#[schemars(with = "ModelVerification")]
	pub verification: Verification,
	pub occurred: Option<TimeRange>,
	pub entities: Vec<Entity>,
	pub evidence: Vec<Evidence>,
	pub links: Vec<Link>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MentalModel {
	pub question: String,
	pub automatic_refresh: bool,
}

/// The rule of [`Content::validate_detailed`] a content breaks. It names the
/// rule only: the content is Tenant memory and must not reach a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentValidationError {
	MentalModelQuestionInvalid,
	EmptyText,
	UnitBytesExceeded,
	TooManyEntities,
	TooManyEntityAliases,
	TooManyEvidence,
	TooManyLinks,
	InvertedTimeRange,
	EmptyEntityName,
	EmptyEntityCategory,
	EmptyEntityAlias,
	DuplicateEntityAlias,
	InvalidLink,
	InvalidEvidence,
	DerivedSupportInvalid,
	Serialization,
}
impl std::fmt::Display for ContentValidationError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::MentalModelQuestionInvalid => {
				"mental models require a bounded recurring question"
			}
			Self::EmptyText => "memory text is empty",
			Self::UnitBytesExceeded => "memory content exceeds its byte bound",
			Self::TooManyEntities => "memory content exceeds its entity bound",
			Self::TooManyEntityAliases => "a memory entity exceeds its alias bound",
			Self::TooManyEvidence => "memory content exceeds its evidence bound",
			Self::TooManyLinks => "memory content exceeds its link bound",
			Self::InvertedTimeRange => "memory time range ends before it starts",
			Self::EmptyEntityName => "a memory entity has an empty name",
			Self::EmptyEntityCategory => "a memory entity has an empty category",
			Self::EmptyEntityAlias => "a memory entity has an empty alias",
			Self::DuplicateEntityAlias => {
				"a memory entity repeats its name or an alias, ignoring case and whitespace"
			}
			Self::InvalidLink => "invalid memory link",
			Self::InvalidEvidence => "invalid memory evidence revision",
			Self::DerivedSupportInvalid => {
				"derived memory must be unverified and supported by admitted units"
			}
			Self::Serialization => "memory content cannot be serialized",
		})
	}
}
impl std::error::Error for ContentValidationError {}

impl Entity {
	fn validate(&self, bounds: &Bounds) -> std::result::Result<(), ContentValidationError> {
		if self.name.trim().is_empty() {
			return Err(ContentValidationError::EmptyEntityName);
		}
		if self.category.trim().is_empty() {
			return Err(ContentValidationError::EmptyEntityCategory);
		}
		if self.aliases.len() > bounds.max_entities {
			return Err(ContentValidationError::TooManyEntityAliases);
		}
		if self.aliases.iter().any(|alias| alias.trim().is_empty()) {
			return Err(ContentValidationError::EmptyEntityAlias);
		}
		if self.keys().len() != self.aliases.len() + 1 {
			return Err(ContentValidationError::DuplicateEntityAlias);
		}
		Ok(())
	}
}

impl Content {
	pub fn validate(&self, bounds: &Bounds) -> Result<()> {
		self.validate_detailed(bounds)
			.map_err(|error| Error::Invalid(error.to_string()))
	}

	/// Check every rule of stored content and name the first one broken.
	pub fn validate_detailed(
		&self,
		bounds: &Bounds,
	) -> std::result::Result<(), ContentValidationError> {
		if (self.kind == Kind::MentalModel) != self.mental_model.is_some()
			|| self.mental_model.as_ref().is_some_and(|m| {
				m.question.trim().is_empty() || m.question.len() > bounds.max_input_bytes
			}) {
			return Err(ContentValidationError::MentalModelQuestionInvalid);
		}
		if self.text.trim().is_empty() {
			return Err(ContentValidationError::EmptyText);
		}
		let bytes = serde_json::to_vec(self).map_err(|_| ContentValidationError::Serialization)?;
		if bytes.len() > bounds.max_unit_bytes {
			return Err(ContentValidationError::UnitBytesExceeded);
		}
		if self.entities.len() > bounds.max_entities {
			return Err(ContentValidationError::TooManyEntities);
		}
		if self.evidence.len() > bounds.max_evidence {
			return Err(ContentValidationError::TooManyEvidence);
		}
		if self.links.len() > bounds.max_links {
			return Err(ContentValidationError::TooManyLinks);
		}
		if self
			.occurred
			.as_ref()
			.is_some_and(|time| time.start > time.end)
		{
			return Err(ContentValidationError::InvertedTimeRange);
		}
		for entity in &self.entities {
			entity.validate(bounds)?;
		}
		if self.links.iter().any(|link| {
			link.target.is_nil()
				|| link.revision < 1
				|| !link.weight.is_finite()
				|| !(0.0..=1.0).contains(&link.weight)
		}) {
			return Err(ContentValidationError::InvalidLink);
		}
		for evidence in &self.evidence {
			let valid = match evidence {
				Evidence::Publication { id, revision } => !id.is_nil() && *revision > 0,
				Evidence::Unit { bank, id, revision } => {
					bank.validate().is_ok() && !id.is_nil() && *revision > 0
				}
				Evidence::Message {
					id,
					revision,
					digest,
				}
				| Evidence::Deliverable {
					id,
					revision,
					digest,
				} => !id.is_nil() && *revision > 0 && !digest.is_empty(),

				Evidence::HumanResponse {
					id,
					run_id,
					revision,
					digest,
				} => !id.is_nil() && !run_id.is_nil() && *revision > 0 && !digest.is_empty(),
				Evidence::ExternalCall {
					run_id,
					key,
					scope,
					digest,
				} => {
					!run_id.is_nil()
						&& !key.is_empty() && key.len() <= 512
						&& !scope.connection.is_nil()
						&& !digest.is_empty()
				}
				Evidence::DriveFile { file } => file.valid(),
				Evidence::Run {
					id,
					revision,
					digest,
				} => !id.is_nil() && *revision > 0 && !digest.is_empty(),
				Evidence::JournalRange {
					run_id,
					from_seq,
					through_seq,
				} => {
					!run_id.is_nil()
						&& *from_seq > 0 && from_seq <= through_seq
						&& *through_seq <= i64::MAX as u64
				}
			};
			if !valid {
				return Err(ContentValidationError::InvalidEvidence);
			}
		}
		if self.kind.derived()
			&& (!matches!(
				self.verification,
				Verification::Unverified | Verification::Recorded
			) || self.evidence.is_empty()
				|| self
					.evidence
					.iter()
					.any(|e| !matches!(e, Evidence::Unit { .. } | Evidence::Publication { .. })))
		{
			return Err(ContentValidationError::DerivedSupportInvalid);
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeletionMark {
	PersonDeleted {
		deleted_unit: Uuid,
		deleted_bank: Bank,
		deleted_text: String,
		note: String,
	},
}

impl DeletionMark {
	/// Replaces the deleted Unit's quote in marks, notices, and its tombstone
	/// once the purge job erases that Unit's body. The mark itself remains.
	pub const PURGED_TEXT: &str = "[Purged: the text of the deleted fact is no longer kept.]";

	pub fn new(deleted_unit: Uuid, deleted_bank: Bank, deleted_text: String) -> Self {
		Self::PersonDeleted {
			deleted_unit,
			deleted_bank,
			deleted_text,
			note: "Check before use: a person deleted the quoted fact as wrong. Rely on this fact only if it does not depend on the deleted fact.".into(),
		}
	}

	pub fn deleted_bank(&self) -> &Bank {
		match self {
			Self::PersonDeleted { deleted_bank, .. } => deleted_bank,
		}
	}

	pub fn deleted_unit(&self) -> Uuid {
		match self {
			Self::PersonDeleted { deleted_unit, .. } => *deleted_unit,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeletionNotice {
	pub deleted_unit: Uuid,
	pub deleted_text: String,
	pub read_deleted_unit: bool,
	pub marked_facts: Vec<MarkedFact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkedFact {
	pub id: Uuid,
	pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Unit {
	pub id: Uuid,
	pub bank: Bank,
	pub revision: i64,
	pub content: Content,
	pub learned_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	pub deleted: bool,
	pub stale: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub deletion_marks: Vec<DeletionMark>,
}
impl Unit {
	pub fn evidence(&self) -> Evidence {
		Evidence::Unit {
			bank: self.bank.clone(),
			id: self.id,
			revision: self.revision,
		}
	}
	pub fn visible(&self) -> bool {
		!self.deleted && !self.stale && self.content.verification != Verification::Contradicted
	}
}

/// One Unit as a mutation returned it, with every field of [`Unit`].
/// `unchanged` marks a correction identical to the current revision (#127
/// decision 2): the revision stayed, no history was recorded and no Run that
/// read the Unit stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Mutated {
	#[serde(flatten)]
	pub unit: Unit,
	pub unchanged: bool,
}
impl Mutated {
	/// Pair each returned Unit with the change that produced it. A changed
	/// `Correct` or `Delete` always moves the revision past `expected_revision`,
	/// so a `Correct` that kept it was identical. This holds for a first write
	/// and for the receipt replay that rebuilds the same result.
	pub fn of(changes: &[Change], units: Vec<Unit>) -> Vec<Self> {
		units
			.into_iter()
			.map(|unit| {
				let unchanged = changes.iter().any(|change| {
					matches!(change, Change::Correct { id, expected_revision, .. }
						if *id == unit.id && *expected_revision == unit.revision)
				});
				Self { unit, unchanged }
			})
			.collect()
	}
}

/// These are operational caps, not unapproved product latency/quality targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bounds {
	pub max_unit_bytes: usize,
	pub max_input_bytes: usize,
	pub max_units: usize,
	pub max_candidates: usize,
	pub max_entities: usize,
	pub max_evidence: usize,
	pub max_links: usize,
	pub max_graph_hops: usize,
	pub max_graph_visits: usize,
	pub max_results: usize,
	pub max_context_tokens: usize,
	pub max_model_calls: usize,
	pub max_retries: usize,
	pub max_call_seconds: u32,
}
// Older Registry entries and pinned Bindings carry removed per-call caps.
fn deserialize_policy_bounds<'de, D: serde::Deserializer<'de>>(
	decoder: D,
) -> std::result::Result<Bounds, D::Error> {
	let mut bounds = serde_json::Value::deserialize(decoder)?;
	if let Some(fields) = bounds.as_object_mut() {
		fields.remove("max_model_tokens");
		fields.remove("max_cost_micros");
	}
	serde_json::from_value(bounds).map_err(serde::de::Error::custom)
}

impl Bounds {
	pub fn validate(&self) -> Result<()> {
		let finite = [
			self.max_unit_bytes,
			self.max_input_bytes,
			self.max_units,
			self.max_candidates,
			self.max_entities,
			self.max_evidence,
			self.max_links,
			self.max_graph_hops,
			self.max_graph_visits,
			self.max_results,
			self.max_context_tokens,
			self.max_model_calls,
			self.max_retries,
			self.max_call_seconds as usize,
		];
		if finite.contains(&0)
			|| finite.iter().any(|bound| *bound > i32::MAX as usize)
			|| self.max_retries == 0
			|| self.max_candidates > self.max_units
			|| self.max_results > self.max_candidates
		{
			return Err(Error::Invalid(
				"memory bounds must be finite and internally consistent".into(),
			));
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
	pub extraction: RoleModel,
	pub derivation: RoleModel,
	pub reflection: RoleModel,
	pub embedding: Option<EntityRef>,
	pub reranker: EntityRef,
	pub tokenizer: EntityRef,
	/// Explicit cosine cutoff for derived graph edges, in millionths (1..=1_000_000).
	pub semantic_link_min_similarity_millionths: u32,
	/// Explicit rates for the pinned role versions, in microcurrency per million tokens.
	pub prices: Prices,
	pub retention: Retention,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub decay: Option<Decay>,
	/// Maximal Marginal Relevance weight in millionths (1..=1_000_000; 700_000 is λ = 0.7).
	/// Unset keeps relevance-only recall; changing it is a new policy version.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub diversity_lambda_millionths: Option<u32>,
	#[serde(deserialize_with = "deserialize_policy_bounds")]
	pub bounds: Bounds,
	pub learn_from_runs: bool,
	/// Automatic work is explicit and pinned to this Registry policy version.
	pub maintain_observations: bool,
	pub refresh_mental_models: bool,
	/// Search by meaning with the embedding of the bank's Thread semantic
	/// index, when that index is enabled. Without one, recall stays keyword,
	/// time and link search. Exclusive with a pinned `embedding` role (#1123).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub thread_index_embedding: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Decay {
	pub half_life_days: u32,
	pub prior_floor_millionths: u32,
	pub dormancy: Option<Dormancy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Dormancy {
	pub threshold_millionths: u32,
	pub interval_hours: u32,
	pub batch: usize,
	pub include_preferences: bool,
	pub include_procedures: bool,
}

/// Explicit finite limits for memory-owned records. Tombstone identities remain
/// inside max_unit_records so expiry cannot reopen a deleted identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Retention {
	pub unit_max_age_days: Option<u32>,
	pub candidate_days: u32,
	pub history_days: u32,
	pub history_versions: usize,
	pub model_result_days: u32,
	pub backup_days: u32,
	pub purge_after_seconds: u32,
	pub purge_batch: usize,
	pub max_unit_records: usize,
	pub max_model_operations: usize,
}
impl Retention {
	/// Logical expiry is checked at delivery, independently of asynchronous cleanup.
	pub fn unit_expired(&self, learned_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
		self.unit_max_age_days.is_some_and(|days| {
			learned_at
				.checked_add_signed(chrono::Duration::days(i64::from(days)))
				.is_none_or(|expires_at| expires_at <= now)
		})
	}
	pub fn validate(&self, bounds: &Bounds) -> Result<()> {
		if [
			self.candidate_days,
			self.history_days,
			self.model_result_days,
			self.backup_days,
		]
		.iter()
		.any(|v| !(1..=3650).contains(v))
			|| self
				.unit_max_age_days
				.is_some_and(|v| !(1..=3650).contains(&v))
			|| !(1..=86_400).contains(&self.purge_after_seconds)
			|| !(1..=1024).contains(&self.purge_batch)
			|| !(1..=1024).contains(&self.history_versions)
			|| self.max_unit_records < bounds.max_units
			|| self.max_unit_records > i32::MAX as usize
			|| !(1..=i32::MAX as usize).contains(&self.max_model_operations)
		{
			return Err(Error::Invalid("memory retention requires finite, consistent record, history, purge and backup limits".into()));
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Prices {
	pub extraction: Rate,
	pub derivation: Rate,
	pub reflection: Rate,
	pub embedding: Rate,
	pub reranker: Rate,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Rate {
	pub input_per_million: u64,
	pub output_per_million: u64,
}
impl Rate {
	pub fn charge(self, input: u64, output: u64) -> Result<u64> {
		let numerator = (u128::from(input) * u128::from(self.input_per_million))
			.checked_add(u128::from(output) * u128::from(self.output_per_million))
			.ok_or_else(|| Error::Invalid("memory price overflow".into()))?;
		u64::try_from(numerator.div_ceil(1_000_000))
			.map_err(|_| Error::Invalid("memory price overflow".into()))
	}
}
impl Policy {
	/// Registry dependencies; AgentModel is supplied by the Run itself.
	pub fn role_references(&self) -> Vec<(&EntityRef, &'static str)> {
		let mut references = Vec::new();
		for role in [&self.extraction, &self.derivation, &self.reflection] {
			if let RoleModel::Entry(reference) = role {
				references.push((reference, "model"));
			}
		}
		if let Some(reference) = &self.embedding {
			references.push((reference, "embedding"));
		}
		references.push((&self.reranker, "reranker"));
		references.push((&self.tokenizer, "tokenizer"));
		references
	}
	pub fn validate(&self) -> Result<()> {
		self.bounds.validate()?;
		if self.thread_index_embedding && self.embedding.is_some() {
			return Err(Error::Invalid(
				"memory uses either a pinned embedding or its Thread index embedding".into(),
			));
		}
		if !(1..=1_000_000).contains(&self.semantic_link_min_similarity_millionths) {
			return Err(Error::Invalid(
				"memory semantic graph cutoff must be explicit and positive".into(),
			));
		}
		if self
			.diversity_lambda_millionths
			.is_some_and(|lambda| !(1..=1_000_000).contains(&lambda))
		{
			return Err(Error::Invalid(
				"memory diversity lambda must be within 1..=1_000_000 millionths".into(),
			));
		}
		self.retention.validate(&self.bounds)?;
		if let Some(decay) = &self.decay
			&& (!(1..=3650).contains(&decay.half_life_days)
				|| decay.prior_floor_millionths > 1_000_000
				|| decay.dormancy.as_ref().is_some_and(|d| {
					!(1..=999_999).contains(&d.threshold_millionths)
						|| !(1..=8760).contains(&d.interval_hours)
						|| !(1..=1024).contains(&d.batch)
				})) {
			return Err(Error::Invalid(
				"invalid memory decay or dormancy bounds".into(),
			));
		}
		for role in [&self.extraction, &self.derivation, &self.reflection] {
			role.validate()?;
		}
		for role in self
			.embedding
			.iter()
			.chain([&self.reranker, &self.tokenizer])
		{
			if role.id.trim().is_empty() || role.version.trim().is_empty() {
				return Err(Error::Invalid(
					"every memory role needs a versioned Registry reference".into(),
				));
			}
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
	Add {
		id: Uuid,
		content: Content,
	},
	Correct {
		id: Uuid,
		expected_revision: i64,
		content: Content,
	},
	Delete {
		id: Uuid,
		expected_revision: i64,
	},
}
impl Change {
	pub fn id(&self) -> Uuid {
		match self {
			Self::Add { id, .. } | Self::Correct { id, .. } | Self::Delete { id, .. } => *id,
		}
	}
	pub fn expected_revision(&self) -> i64 {
		match self {
			Self::Add { .. } => 0,
			Self::Correct {
				expected_revision, ..
			}
			| Self::Delete {
				expected_revision, ..
			} => *expected_revision,
		}
	}
	pub fn validate(&self, bounds: &Bounds) -> Result<()> {
		if self.id().is_nil()
			|| self.expected_revision() == i64::MAX
			|| (!matches!(self, Self::Add { .. }) && self.expected_revision() < 1)
		{
			return Err(Error::Invalid(
				"memory mutation requires an observed unit revision".into(),
			));
		}
		if let Self::Add { content, .. } | Self::Correct { content, .. } = self {
			content.validate(bounds)?;
		}
		Ok(())
	}
}

/// The complete request is the idempotency identity; keys cannot replay different content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mutation {
	pub operation_id: Uuid,
	pub provider: EntityRef,
	pub bank: Bank,
	pub changes: Vec<Change>,
}
impl Mutation {
	pub fn validate(&self, policy: &Policy) -> Result<()> {
		self.validate_bounds(&policy.bounds)
	}
	pub fn validate_bounds(&self, bounds: &Bounds) -> Result<()> {
		bounds.validate()?;
		self.bank.validate()?;
		if self.operation_id.is_nil()
			|| self.changes.is_empty()
			|| self.changes.len() > bounds.max_candidates
			|| self.provider.id.trim().is_empty()
			|| self.provider.version.trim().is_empty()
		{
			return Err(Error::Invalid("invalid memory mutation".into()));
		}
		let mut ids = std::collections::BTreeSet::new();
		for change in &self.changes {
			change.validate(bounds)?;
			if !ids.insert(change.id()) {
				return Err(Error::Invalid("duplicate memory unit in mutation".into()));
			}
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
	pub id: Uuid,
	pub bank: Bank,
	pub revision: i64,
	pub run: Evidence,
	pub content: Content,
	pub state: CandidateState,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CandidateState {
	Pending,
	Admitted,
	Rejected,
	Invalidated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Recall {
	Disabled,
	Empty,
	NoSpace,
	Ready { units: Vec<Unit> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecallQuery {
	pub text: String,
	pub time: Option<TimeRange>,
	pub kinds: Vec<Kind>,
	pub max_tokens: usize,
}

/// Exact source associations narrow an already authorized set of facts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SourceFilter {
	pub thread: Option<Uuid>,
	pub run: Option<Uuid>,
	pub user: Option<String>,
	pub role: Option<UserRole>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UserRole {
	Author,
	Requester,
	Mentioned,
}

impl SourceFilter {
	pub fn validate(&self) -> Result<()> {
		if self.thread.is_some_and(|id| id.is_nil())
			|| self.run.is_some_and(|id| id.is_nil())
			|| self
				.user
				.as_ref()
				.is_some_and(|user| user.trim().is_empty() || user.len() > 256)
			|| (self.user.is_none() && self.role.is_some())
		{
			return Err(Error::Invalid("invalid memory source filter".into()));
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceQuery {
	/// The current Node when omitted. A named Node requires current access.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node: Option<crate::nodes::NodeName>,
	/// Omit for listing or inspecting an exact Unit.
	pub text: Option<String>,
	pub id: Option<Uuid>,
	#[serde(default)]
	pub source: SourceFilter,
	pub max_tokens: usize,
}

impl SourceQuery {
	pub fn validate(&self, bounds: &Bounds, semantic: bool) -> Result<()> {
		self.source.validate()?;
		if self.max_tokens > bounds.max_context_tokens
			|| self.id.is_some_and(|id| id.is_nil())
			|| self
				.text
				.as_ref()
				.is_some_and(|text| text.trim().is_empty() || text.len() > bounds.max_input_bytes)
			|| (semantic && self.text.is_none())
		{
			return Err(Error::Invalid("invalid bounded memory source query".into()));
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reflection {
	pub text: String,
	pub evidence: Vec<Evidence>,
}

#[cfg(test)]
mod tests;
