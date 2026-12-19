//! Document identity and Run-start index budgets (ADR 0217 and 0218).
use crate::{Error, Result, nodes::NodeName};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
	Personal(PersonalOwner),
	Node(NodeName),
	Tenant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PersonalOwner {
	Subject(String),
	Duty {
		duty_id: Uuid,
		thread_generation: i64,
	},
	RemoteParticipant {
		home_node: String,
		participant: String,
	},
}

impl PersonalOwner {
	/// Stable non-negative generation derived from a Duty's own Thread UUID.
	/// Handover keeps the Thread UUID (ADR 0142); deleting and replacing it
	/// assigns a new UUID and rotates the partition (ADR 0145).
	pub fn duty_thread_generation(thread: Uuid) -> i64 {
		use sha2::{Digest, Sha256};
		let bytes = Sha256::digest(thread.as_bytes());
		i64::from_be_bytes(bytes[..8].try_into().expect("digest prefix")) & i64::MAX
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentKind {
	Index,
	Topic,
	Episode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeMaturity {
	Episode,
	Pattern,
	Convention,
	Candidate,
}

/// Exact UTF-8 identity, without filesystem resolution, folding or URL decoding.
/// Relative paths up to 512 bytes, components up to 128 bytes. Only Unicode
/// letters/numbers and ASCII dot, underscore and hyphen are allowed in a name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct DocumentPath(String);

impl DocumentPath {
	pub fn parse(path: &str) -> Result<Self> {
		path.to_owned().try_into()
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for DocumentPath {
	type Error = Error;

	fn try_from(path: String) -> Result<Self> {
		if path.len() > 512
			|| path.split('/').any(|name| {
				matches!(name, "" | "." | "..")
					|| name.len() > 128
					|| !name
						.chars()
						.all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
			}) {
			return Err(Error::Invalid("invalid memory document path".into()));
		}
		Ok(Self(path))
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProvenanceRef {
	pub source_id: Uuid,
	pub source_revision: i64,
	pub grant_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceRevocationKind {
	Unshare { grant_id: Uuid },
	AccessLoss { subject: String },
	Deletion,
	Erasure,
}

/// Per-scope token ceilings in delivery order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexAllocation {
	pub tenant: usize,
	pub node: usize,
	pub personal: usize,
}

impl Default for IndexAllocation {
	fn default() -> Self {
		Self {
			tenant: 600,
			node: 500,
			personal: 400,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexBudget {
	/// Prefix lengths in Tenant, Node, Personal order. Zero demand skips a scope.
	pub tokens: [usize; 3],
	pub truncated: bool,
}

impl IndexAllocation {
	pub const MAX_TOKENS: usize = 1500;

	/// Allocate prefixes in priority order, equivalently cutting Personal first.
	pub fn allocate(self, requested: [usize; 3]) -> IndexBudget {
		let mut left = Self::MAX_TOKENS;
		let caps = [self.tenant, self.node, self.personal];
		let tokens = std::array::from_fn(|i| {
			let take = requested[i].min(caps[i]).min(left);
			left -= take;
			take
		});
		IndexBudget {
			tokens,
			truncated: tokens != requested,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::memory::{ModelVerification, Verification};

	#[test]
	fn paths_are_checked_even_on_deserialization() {
		let path = "手順/実行_1-v2.md";
		assert_eq!(DocumentPath::parse(path).unwrap().as_str(), path);
		for bad in [
			"",
			".",
			"..",
			"/x",
			"x/",
			"a/../b",
			"a/./b",
			"a//b",
			"a b",
			"x%2fy",
			r"x\y",
			"a\n",
			&"あ".repeat(43),
			&format!("{}a", "a/".repeat(256)),
		] {
			assert!(serde_json::from_value::<DocumentPath>(bad.into()).is_err());
		}
	}

	#[test]
	fn only_host_records_round_trip_verified() {
		for value in ["unverified", "recorded", "supported", "contradicted"] {
			let state: ModelVerification = serde_json::from_value(value.into()).unwrap();
			assert_eq!(
				serde_json::to_value(Verification::from(state)).unwrap(),
				value
			);
		}
		let verified = serde_json::to_value(Verification::Verified).unwrap();
		assert_eq!(verified, "verified");
		assert!(serde_json::from_value::<ModelVerification>(verified.clone()).is_err());
		assert!(
			serde_json::from_value::<Verification>(verified)
				.unwrap()
				.is_host_only()
		);
	}

	#[test]
	fn budgets_preserve_prefixes_and_never_overflow() {
		let max = usize::MAX;
		let defaults = IndexAllocation::default();
		assert_eq!(
			defaults.allocate([max; 3]),
			IndexBudget {
				tokens: [600, 500, 400],
				truncated: true
			}
		);
		assert!(!defaults.allocate([600, 500, 0]).truncated);
		let wide = IndexAllocation {
			tenant: max,
			node: max,
			personal: max,
		};
		assert_eq!(wide.allocate([700, 600, 400]).tokens, [700, 600, 200]);
		assert_eq!(wide.allocate([700, max, 400]).tokens, [700, 800, 0]);
		assert_eq!(wide.allocate([max; 3]).tokens, [1500, 0, 0]);
	}
}
