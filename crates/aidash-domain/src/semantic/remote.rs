//! Home-owned semantic wire contracts and pure operation invariants.
use super::Failure;
use crate::registry::EntityRef;

/// Portable validation keeps malformed contracts, JSON failures and semantic
/// recovery reasons distinct at every adapter boundary.
#[derive(Debug, thiserror::Error)]
pub enum ContractError {
	#[error(transparent)]
	Domain(#[from] crate::Error),
	#[error(transparent)]
	Json(#[from] serde_json::Error),
	#[error(transparent)]
	Semantic(Failure),
}
pub type Result<T> = std::result::Result<T, ContractError>;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "RemoteSemanticRequest")]
pub enum Request {
	/// No Home semantic retrieval.
	Disabled {},
	RequiredHome {
		embedding: EntityRef,
		/// An explicitly selected Home logical participant. Executor-local banks
		/// and similarly named Registry entries never substitute for this mapping.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		native: Option<Box<NativeRequest>>,
	},
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeRequest {
	pub participant: Uuid,
	pub expected_revision: i64,
	pub provider: EntityRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeBank {
	pub bank: crate::memory::Bank,
	pub provider: Provider,
	pub roles: Vec<Provider>,
	pub max_context_tokens: usize,
	/// Home's pinned retention for disposable receiver quotations.
	pub cache_max_age_seconds: u64,
	pub cache_max_attempts: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeBinding {
	pub selection: NativeRequest,
	pub generation: Option<NativeOrigin>,
	pub participant: crate::memory::Binding,
	pub agent: Provider,
	pub banks: Vec<NativeBank>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeOrigin {
	pub node_id: String,
	pub intent_id: Uuid,
}
impl Default for Request {
	fn default() -> Self {
		Self::Disabled {}
	}
}
/// The configuration digest includes the credential *reference*, never its value.
/// Only the owning node resolves that reference and executes the provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RemoteSemanticProvider")]
pub struct Provider {
	pub node_id: String,
	pub entry: EntityRef,
	pub digest: String,
	pub configuration_digest: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "RemoteSemanticBinding")]
pub enum Binding {
	/// No Home semantic retrieval.
	Disabled {},
	RequiredHome {
		home_lineage: Vec<crate::generation::remote::Ancestor>,
		execution_lineage: Vec<crate::generation::remote::Ancestor>,
		version: u32,
		/// Zero for native memory: index generations never identify canonical Unit reads.
		index_revision: i64,
		index_digest: String,
		embedding: Box<Provider>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		native: Option<Box<NativeBinding>>,
	},
}
impl Default for Binding {
	fn default() -> Self {
		Self::Disabled {}
	}
}
impl Binding {
	/// Whether Home semantic retrieval is disabled.
	pub fn disabled(&self) -> bool {
		matches!(self, Self::Disabled { .. })
	}
	pub fn request(&self) -> Request {
		match self {
			Self::Disabled {} => Request::Disabled {},
			Self::RequiredHome {
				embedding, native, ..
			} => Request::RequiredHome {
				embedding: embedding.entry.clone(),
				native: native
					.as_ref()
					.map(|binding| Box::new(binding.selection.clone())),
			},
		}
	}
}

impl NativeBinding {
	/// The one bank a memory tool of a Run executing for another Home writes: the Agent's
	/// participant bank on the Home. A published Thread bank is read, never written (ADR 0126).
	pub fn write_bank(&self) -> &crate::memory::Bank {
		&self.participant.bank
	}
	/// Whether the write bank is private to the Agent, which a tool write requires.
	pub fn writes_private_bank(&self) -> bool {
		self.participant.bank.participant.is_some()
	}
	/// What a saved grant is compared with: this binding, resolved now, naming the
	/// built-in Memory by the digests the grant saved. The Node serves the running
	/// release's bytes under the version earlier releases used (ADR 0202). Any other
	/// provider change stays a difference.
	pub fn pinned_by(mut self, saved: &Self) -> Self {
		use crate::registry::bindings::memory_defaults::describes_builtin_memory;
		for (current, saved) in self.banks.iter_mut().zip(&saved.banks) {
			if current.provider != saved.provider
				&& describes_builtin_memory(&current.provider)
				&& describes_builtin_memory(&saved.provider)
			{
				current.provider.digest = saved.provider.digest.clone();
				current.provider.configuration_digest = saved.provider.configuration_digest.clone();
			}
		}
		self
	}
	/// The banks a tool recall reads: the declared participant and published Thread banks.
	pub fn read_banks(&self) -> &[NativeBank] {
		&self.banks
	}
}

impl Binding {
	pub fn native(&self) -> Option<&NativeBinding> {
		match self {
			Self::RequiredHome { native, .. } => native.as_deref(),
			Self::Disabled { .. } => None,
		}
	}
	/// [`NativeBinding::pinned_by`] for the whole binding of a saved grant.
	pub fn pinned_by(mut self, saved: &Self) -> Self {
		if let Self::RequiredHome {
			native: Some(current),
			..
		} = &mut self
			&& let Some(saved) = saved.native()
		{
			**current = (**current).clone().pinned_by(saved);
		}
		self
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Boundary {
	pub step: i32,
	pub input_sequence: i64,
	pub task_revision: i64,
	pub inputs_digest: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
	pub id: Uuid,
	pub home_node: String,
	pub grant_id: Uuid,
	pub admission_id: Uuid,
	pub boundary: Boundary,
	pub inputs: Vec<InputRead>,
	pub query: String,
	pub max_tokens: usize,
	pub metadata: Value,
}
impl Operation {
	pub fn validate(&self) -> Result<()> {
		if self.id.is_nil()
			|| self.grant_id.is_nil()
			|| self.admission_id.is_nil()
			|| self.query.trim().is_empty()
			|| self.query.len() > MAX_QUERY_BYTES
			|| !(1..=32768).contains(&self.max_tokens)
			|| self.boundary.step < 0
			|| self.boundary.input_sequence < 0
			|| self.inputs.len() > 200
			|| self
				.inputs
				.windows(2)
				.any(|pair| pair[0].sequence >= pair[1].sequence)
			|| self
				.inputs
				.iter()
				.any(|input| input.sequence <= 0 || input.sequence > self.boundary.input_sequence)
			|| !self.metadata.is_object()
			|| serde_json::to_vec(&self.metadata)?.len() > 4096
		{
			return Err(crate::Error::Invalid("invalid remote semantic operation".into()).into());
		}
		crate::nodes::validate_node_ref(&self.home_node)?;
		Ok(())
	}
	pub fn digest(&self) -> Result<String> {
		Ok(crate::registry::rules::digest(&serde_json::to_value(self)?))
	}
	pub fn set_id(&mut self) -> Result<()> {
		use sha2::{Digest, Sha256};
		self.id = Uuid::nil();
		let hash = Sha256::digest(serde_json::to_vec(self)?);
		let mut bytes = [0; 16];
		bytes.copy_from_slice(&hash[..16]);
		bytes[6] = (bytes[6] & 0x0f) | 0x80;
		bytes[8] = (bytes[8] & 0x3f) | 0x80;
		self.id = Uuid::from_bytes(bytes);
		Ok(())
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRead {
	pub entry_id: Uuid,
	pub revision: i64,
	pub content_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
	pub operation_id: Uuid,
	pub operation_digest: String,
	pub home_node: String,
	pub tenant: String,
	/// Stored receipts say `workspace_id` before #1008.
	#[serde(alias = "workspace_id")]
	pub thread_id: Uuid,
	pub grant_id: Uuid,
	pub admission_id: Uuid,
	pub executor: String,
	pub binding: Binding,
	pub retrieved_at: DateTime<Utc>,
	pub query_truncated: bool,
	pub candidate_digest: String,
	pub sources: Vec<SourceRead>,
	pub result: super::results::SearchResult,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub memory: Option<NativeContext>,
	pub estimated_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeContext {
	pub banks: Vec<NativeRecall>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRecall {
	pub bank: crate::memory::Bank,
	pub provider: EntityRef,
	pub recall: crate::memory::Recall,
}

/// The longest query a Receiver sends its Home.
pub const MAX_QUERY_BYTES: usize = 32_768;

/// Deterministic truncation is applied to the bytes actually sent and charged.
pub fn bounded_query(query: &str, max_bytes: usize) -> (String, bool) {
	let mut end = query.len().min(max_bytes);
	while !query.is_char_boundary(end) {
		end -= 1;
	}
	(query[..end].to_owned(), end < query.len())
}

#[cfg(test)]
mod tests {
	use super::*;
	#[rstest::rstest]
	#[case(0, "", true)]
	#[case(1, "a", true)]
	#[case(3, "a", true)]
	#[case(4, "a日", true)]
	#[case(7, "a日本", false)]
	fn query_limits_count_bytes_without_splitting_utf8(
		#[case] limit: usize,
		#[case] text: &str,
		#[case] truncated: bool,
	) {
		assert_eq!(bounded_query("a日本", limit), (text.into(), truncated));
	}
	#[test]
	fn required_home_rejects_removed_compaction_decider() {
		let request = serde_json::json!({
			"mode": "required_home",
			"embedding": {"id":"embedding", "version":"1.0.0"},
			"decider": {"id":"judge", "version":"1.0.0"}
		});
		assert!(serde_json::from_value::<Request>(request).is_err());
	}
	#[test]
	fn disabled_is_the_only_implicit_mode() {
		assert!(
			serde_json::from_value::<Binding>(
				serde_json::json!({"mode":"disabled","embedding":{}})
			)
			.is_err()
		);
		assert_eq!(
			serde_json::to_value(Binding::default()).unwrap(),
			serde_json::json!({"mode":"disabled"})
		);
		assert_eq!(Request::default(), Request::Disabled {});
		assert_eq!(Binding::default(), Binding::Disabled {});
		assert!(
			serde_json::from_value::<Request>(serde_json::json!({"mode":"required_home"})).is_err()
		);
		assert!(
			serde_json::from_value::<Request>(
				serde_json::json!({"mode":"disabled","embedding":{}})
			)
			.is_err()
		);
		assert!(
			serde_json::from_value::<Request>(serde_json::json!({
				"mode":"disabled", "summarizer":{"id":"model","version":"1.0.0"}
			}))
			.is_err()
		);
	}
}

pub use super::InputRead;

#[cfg(test)]
mod operation_tests;

pub mod journal;

pub mod status;

pub mod disclosure;

pub mod reuse;

#[cfg(test)]
mod native_tool_tests {
	use super::*;
	use crate::memory::Bank;

	fn bank(participant: Option<Uuid>) -> Bank {
		Bank {
			home: "aidash://home/node".into(),
			tenant: "tenant".into(),
			thread: Uuid::from_u128(1),
			participant,
		}
	}
	fn provider() -> Provider {
		Provider {
			node_id: "aidash://home".into(),
			entry: EntityRef {
				id: "memory".into(),
				version: "1".into(),
			},
			digest: "d".into(),
			configuration_digest: "c".into(),
		}
	}
	fn declared(bank: Bank) -> NativeBank {
		NativeBank {
			bank,
			provider: provider(),
			roles: vec![],
			max_context_tokens: 1,
			cache_max_age_seconds: 1,
			cache_max_attempts: 1,
		}
	}
	fn binding() -> NativeBinding {
		let participant = bank(Some(Uuid::from_u128(2)));
		NativeBinding {
			selection: NativeRequest {
				participant: Uuid::from_u128(2),
				expected_revision: 1,
				provider: provider().entry,
			},
			generation: None,
			participant: crate::memory::Binding {
				bank: participant.clone(),
				participant_revision: 1,
				agent: EntityRef {
					id: "agent".into(),
					version: "1".into(),
				},
				provider: provider().entry,
			},
			agent: provider(),
			// The published Thread bank is declared first on purpose.
			banks: vec![declared(bank(None)), declared(participant)],
		}
	}

	#[test]
	fn a_memory_tool_writes_only_the_agents_participant_bank() {
		let binding = binding();
		assert_eq!(binding.write_bank().participant, Some(Uuid::from_u128(2)));
		assert!(binding.writes_private_bank());
		// The shared Thread bank is readable by the tool, and is not the write bank.
		assert!(
			binding
				.read_banks()
				.iter()
				.any(|declared| declared.bank.participant.is_none())
		);
		assert_ne!(binding.write_bank(), &binding.read_banks()[0].bank);
	}

	/// A grant made before the built-in Memory changed under its version still
	/// matches the Home's current binding; an altered provider does not.
	#[test]
	fn a_saved_grant_keeps_the_builtin_memory_of_an_earlier_release() {
		use crate::registry::{
			Entry,
			bindings::memory_defaults::{MEMORY_ID, VERSION, definition},
			rules::digest,
		};
		let describe = |entry: &Entry| Provider {
			node_id: "aidash://home".into(),
			entry: EntityRef {
				id: entry.id.clone(),
				version: entry.version.clone(),
			},
			digest: digest(&serde_json::json!(entry)),
			configuration_digest: digest(&entry.config),
		};
		let with = |entry: &Entry| {
			let mut binding = binding();
			for declared in &mut binding.banks {
				declared.provider = describe(entry);
			}
			binding
		};
		let served = definition(MEMORY_ID, VERSION).unwrap().unwrap();
		let current = with(&served);
		let mut earlier = served.clone();
		earlier.config["context_source"]["query"] = serde_json::json!("task-inputs@1");
		let saved = with(&earlier);
		assert_ne!(current, saved);
		assert_eq!(current.clone().pinned_by(&saved), saved);
		let whole = |native: &NativeBinding| Binding::RequiredHome {
			home_lineage: vec![],
			execution_lineage: vec![],
			version: 1,
			index_revision: 0,
			index_digest: "index".into(),
			embedding: Box::new(native.agent.clone()),
			native: Some(Box::new(native.clone())),
		};
		assert_eq!(whole(&current).pinned_by(&whole(&saved)), whole(&saved));

		let mut other_node = saved.clone();
		other_node.banks[0].provider.node_id = "aidash://other".into();
		assert_ne!(current.clone().pinned_by(&other_node), other_node);

		earlier.config["policy"]["bounds"]["max_units"] = serde_json::json!(63);
		let altered = with(&earlier);
		assert_ne!(whole(&current).pinned_by(&whole(&altered)), whole(&altered));
		assert_ne!(current.pinned_by(&altered), altered);
	}

	#[test]
	fn a_binding_with_a_thread_wide_bank_has_no_private_write_bank() {
		let mut binding = binding();
		binding.participant.bank.participant = None;
		assert!(!binding.writes_private_bank());
	}
}
