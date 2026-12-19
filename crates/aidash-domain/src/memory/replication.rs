//! ADR 0218. A Home heartbeat cannot renew a source lease.
use super::documents::{DocumentKind, MemoryScope};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authority<'a> {
	Node(&'a str),
	Home(&'a str),
}

/// Pin each Personal partition to the Tenant's designated Home. Moving
/// a Node or running a different Agent never moves the subject's authority.
pub fn authority<'a>(scope: &'a MemoryScope, tenant_home: &'a str) -> Authority<'a> {
	match scope {
		MemoryScope::Node(node) => Authority::Node(node.as_str()),
		MemoryScope::Tenant | MemoryScope::Personal(_) => Authority::Home(tenant_home),
	}
}

/// Only Tenant and Personal INDEX and Topic documents replicate read-only
/// from the Home Cell to member Node Cells (ADR 0218). Node documents live
/// with their Node, and Episodes stay at the authoritative Cell.
pub fn is_replicable(scope: &MemoryScope, kind: DocumentKind) -> bool {
	matches!(scope, MemoryScope::Tenant | MemoryScope::Personal(_))
		&& matches!(kind, DocumentKind::Index | DocumentKind::Topic)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxRevocationStaleness(Duration);

impl Default for MaxRevocationStaleness {
	fn default() -> Self {
		Self(Duration::seconds(180))
	}
}

impl MaxRevocationStaleness {
	pub fn seconds(seconds: u32) -> Option<Self> {
		(1..=300)
			.contains(&seconds)
			.then(|| Self(Duration::seconds(seconds.into())))
	}

	pub fn covers(self, now: DateTime<Utc>, verified: DateTime<Utc>) -> bool {
		verified <= now && now - verified < self.0
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fence {
	pub source_id: Uuid,
	pub cell: String,
	pub generation: i64,
	pub epoch: i64,
}

#[derive(Debug, Clone)]
pub struct Watermark {
	pub applied: Fence,
	pub verified_at: DateTime<Utc>,
}

impl Watermark {
	/// An older backup cannot advance a fence even under a new lease.
	pub fn advances(&self, previous: &Self) -> bool {
		self.applied.cell == previous.applied.cell
			&& self.applied.source_id == previous.applied.source_id
			&& self.applied.generation >= previous.applied.generation
			&& self.applied.epoch >= previous.applied.epoch
			&& self.verified_at >= previous.verified_at
	}
}

pub enum Freshness<'a> {
	/// Only the transaction holding the canonical rows and all local sources.
	SingleCell,
	MultiCell {
		generation: i64,
		current_generation: i64,
		home_verified_at: DateTime<Utc>,
		required: &'a [Fence],
		applied: &'a [Watermark],
	},
}

impl Freshness<'_> {
	pub fn proven(self, now: DateTime<Utc>, window: MaxRevocationStaleness) -> bool {
		match self {
			Self::SingleCell => true,
			Self::MultiCell {
				generation,
				current_generation,
				home_verified_at,
				required,
				applied,
			} => {
				generation > 0
					&& generation == current_generation
					&& window.covers(now, home_verified_at)
					&& required.iter().all(|source| {
						!source.cell.is_empty()
							&& source.generation > 0
							&& source.epoch >= 0 && applied.iter().any(|mark| {
							&mark.applied == source && window.covers(now, mark.verified_at)
						})
					})
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::memory::documents::PersonalOwner;

	#[test]
	fn personal_authority_follows_the_subject_across_nodes() {
		let personal = MemoryScope::Personal(PersonalOwner::Subject("reader".into()));
		let duty = MemoryScope::Personal(PersonalOwner::Duty {
			duty_id: Uuid::new_v4(),
			thread_generation: 3,
		});
		let remote = MemoryScope::Personal(PersonalOwner::RemoteParticipant {
			home_node: "east".into(),
			participant: "guest".into(),
		});
		for scope in [personal.clone(), duty, remote, MemoryScope::Tenant] {
			assert_eq!(authority(&scope, "west"), Authority::Home("west"));
			assert!(is_replicable(&scope, DocumentKind::Index));
			assert!(is_replicable(&scope, DocumentKind::Topic));
			assert!(!is_replicable(&scope, DocumentKind::Episode));
		}
		let node = crate::nodes::NodeName::derived("acme");
		let node_scope = MemoryScope::Node(node.clone());
		assert_eq!(
			authority(&node_scope, "west"),
			Authority::Node(node.as_str())
		);
		assert!(!is_replicable(&node_scope, DocumentKind::Index));
		assert!(!is_replicable(&node_scope, DocumentKind::Topic));
		assert!(!is_replicable(&personal, DocumentKind::Episode));
	}

	#[test]
	fn healthy_home_cannot_mask_one_disconnected_source_or_a_changed_fence() {
		let now = Utc::now();
		let sources = ["a", "c"].map(|cell| Fence {
			source_id: Uuid::new_v4(),
			cell: cell.into(),
			generation: 2,
			epoch: 5,
		});
		let mut marks = sources.clone().map(|applied| Watermark {
			applied,
			verified_at: now,
		});
		let verify = |applied: &[Watermark], current_generation, home_verified_at| {
			Freshness::MultiCell {
				generation: 7,
				current_generation,
				home_verified_at,
				required: &sources,
				applied,
			}
			.proven(now, MaxRevocationStaleness::default())
		};
		assert!(verify(&marks, 7, now));
		assert!(!verify(&marks[1..], 7, now));
		assert!(!verify(&marks, 8, now)); // Node moved or database restarted
		assert!(!verify(&marks, 7, now - Duration::seconds(180)));
		marks[0].verified_at = now - Duration::seconds(179);
		assert!(verify(&marks, 7, now));
		marks[0].verified_at -= Duration::seconds(1);
		assert!(!verify(&marks, 7, now));
		marks[0].verified_at = now + Duration::seconds(1);
		assert!(!verify(&marks, 7, now));
		marks[0].verified_at = now;
		marks[0].applied.generation += 1;
		assert!(!verify(&marks, 7, now));
		marks[0].applied.generation -= 1;
		marks[0].applied.epoch -= 1;
		assert!(!verify(&marks, 7, now));
		let mut restored = marks[0].clone();
		restored.applied.generation += 1;
		restored.applied.epoch -= 1;
		assert!(!restored.advances(&marks[0]));
	}

	#[test]
	fn only_local_transactions_skip_the_window() {
		let now = Utc::now();
		assert!(MaxRevocationStaleness::seconds(0).is_none());
		assert!(MaxRevocationStaleness::seconds(301).is_none());
		let window = MaxRevocationStaleness::seconds(1).unwrap();
		assert!(Freshness::SingleCell.proven(now, window));
		assert!(
			!Freshness::MultiCell {
				generation: 1,
				current_generation: 1,
				required: &[],
				applied: &[],
				home_verified_at: now - Duration::seconds(1),
			}
			.proven(now, window)
		);
	}
}
