//! Document identity and Run-start index byte/line budgets (ADR 0241, 0242, 0245).
use crate::{Error, Result, nodes::NodeName};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Unified top-level `Memory Index` virtual path for every Memory Scope (ADR 0241).
pub const INDEX_PATH: &str = "INDEX.md";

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

/// Deterministic UTF-8 byte and line quota for one scope or aggregate ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScopeQuota {
	pub bytes: usize,
	pub lines: usize,
}

/// Per-scope baseline byte/line quotas in delivery order (Tenant -> Node -> Personal).
/// Unused headroom is redistributed in priority order up to the L0 total ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexAllocation {
	pub tenant: ScopeQuota,
	pub node: ScopeQuota,
	pub personal: ScopeQuota,
}

impl Default for IndexAllocation {
	fn default() -> Self {
		Self {
			tenant: ScopeQuota {
				bytes: 22 * 1024,
				lines: 160,
			},
			node: ScopeQuota {
				bytes: 20 * 1024,
				lines: 150,
			},
			personal: ScopeQuota {
				bytes: 18 * 1024,
				lines: 140,
			},
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexBudget {
	/// Granted byte/line budgets in Tenant, Node, Personal order.
	pub scopes: [ScopeQuota; 3],
	pub truncated: bool,
}

fn allocate_axis(
	requested: [usize; 3],
	bases: [usize; 3],
	max_scope: usize,
	max_total: usize,
) -> ([usize; 3], bool) {
	let mut left = max_total;
	let mut granted = [0usize; 3];
	for i in 0..3 {
		let take = requested[i].min(bases[i]).min(max_scope).min(left);
		granted[i] = take;
		left -= take;
	}
	for i in 0..3 {
		let cap = requested[i].min(max_scope);
		let extra = cap.saturating_sub(granted[i]).min(left);
		granted[i] += extra;
		left -= extra;
	}
	(granted, granted != requested)
}

impl IndexAllocation {
	/// Aggregate L0 ceiling across eligible scopes: 60 KiB and 450 lines (ADR 0241 / ADR 0245).
	pub const MAX_BYTES: usize = 60 * 1024;
	pub const MAX_LINES: usize = 450;
	/// Per-scope ceiling matching Claude Code's `MEMORY.md` cap: 25 KiB and 200 lines.
	pub const MAX_SCOPE_BYTES: usize = 25 * 1024;
	pub const MAX_SCOPE_LINES: usize = 200;

	/// Allocate byte and line ceilings in Tenant -> Node -> Personal priority order,
	/// redistributing unused headroom from empty or smaller scopes up to each
	/// scope's 25 KiB / 200-line cap and the 60 KiB / 450-line total ceiling.
	pub fn allocate(self, requested: [ScopeQuota; 3]) -> IndexBudget {
		let (bytes, bytes_truncated) = allocate_axis(
			requested.map(|q| q.bytes),
			[self.tenant.bytes, self.node.bytes, self.personal.bytes],
			Self::MAX_SCOPE_BYTES,
			Self::MAX_BYTES,
		);
		let (lines, lines_truncated) = allocate_axis(
			requested.map(|q| q.lines),
			[self.tenant.lines, self.node.lines, self.personal.lines],
			Self::MAX_SCOPE_LINES,
			Self::MAX_LINES,
		);
		IndexBudget {
			scopes: std::array::from_fn(|i| ScopeQuota {
				bytes: bytes[i],
				lines: lines[i],
			}),
			truncated: bytes_truncated || lines_truncated,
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
	fn budgets_redistribute_unused_headroom_within_per_scope_and_total_ceilings() {
		let max = ScopeQuota {
			bytes: usize::MAX,
			lines: usize::MAX,
		};
		let zero = ScopeQuota::default();
		let defaults = IndexAllocation::default();

		// All three scopes competing: baseline 22/20/18 KiB and 160/150/140 lines (total 60 KiB / 450 lines).
		assert_eq!(
			defaults.allocate([max, max, max]),
			IndexBudget {
				scopes: [defaults.tenant, defaults.node, defaults.personal],
				truncated: true,
			}
		);

		// Personal-only Run receives up to the 25 KiB / 200-line per-scope ceiling via redistribution.
		assert_eq!(
			defaults.allocate([zero, zero, max]),
			IndexBudget {
				scopes: [
					zero,
					zero,
					ScopeQuota {
						bytes: IndexAllocation::MAX_SCOPE_BYTES,
						lines: IndexAllocation::MAX_SCOPE_LINES,
					}
				],
				truncated: true,
			}
		);

		// Small Tenant + full-scope Personal fit without truncation.
		let small_tenant = ScopeQuota {
			bytes: 4_000,
			lines: 30,
		};
		let full_personal = ScopeQuota {
			bytes: IndexAllocation::MAX_SCOPE_BYTES,
			lines: IndexAllocation::MAX_SCOPE_LINES,
		};
		assert_eq!(
			defaults.allocate([small_tenant, zero, full_personal]),
			IndexBudget {
				scopes: [small_tenant, zero, full_personal],
				truncated: false,
			}
		);

		// Tenant + Node both expand up to 25 KiB / 200 lines when Personal is absent (50 KiB / 400 lines total <= 60 KiB / 450 lines).
		let budget = defaults.allocate([max, max, zero]);
		assert!(budget.truncated);
		assert_eq!(
			budget.scopes[0],
			ScopeQuota {
				bytes: IndexAllocation::MAX_SCOPE_BYTES,
				lines: IndexAllocation::MAX_SCOPE_LINES,
			}
		);
		assert_eq!(
			budget.scopes[1],
			ScopeQuota {
				bytes: IndexAllocation::MAX_SCOPE_BYTES,
				lines: IndexAllocation::MAX_SCOPE_LINES,
			}
		);
		assert_eq!(budget.scopes[2], zero);
	}
}
