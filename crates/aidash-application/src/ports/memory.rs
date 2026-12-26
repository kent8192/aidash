//! Authority-scoped memory operations. Database adapters own atomicity and live policy locks.
use crate::Result;
use aidash_domain::{memory::*, registry::EntityRef};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub mod objects;

/// Native adapters retain this ledger outside recoverable database snapshots.
/// Only memory paths consult its serving gate; primary execution remains usable.
#[async_trait]
pub trait MemoryRecovery: Send + Sync {
	/// Verify the durable publication after process startup or uncertain I/O.
	async fn verify(&self) -> Result<()>;
	/// Maintenance commands share the configured independent object adapter.
	fn objects(&self) -> Option<std::sync::Arc<dyn objects::RecoveryObjects>> {
		None
	}
	async fn require_serving(&self) -> Result<()>;
	/// The withdrawals of each of these sources, in their order, from one read of
	/// the ledger. A source without any has an empty list.
	async fn withdrawals(
		&self,
		sources: &BTreeSet<Uuid>,
	) -> Result<BTreeMap<Uuid, Vec<documents::SourceRevocationKind>>>;
	async fn withdraw(
		&self,
		source: Uuid,
		prior: &[documents::SourceRevocationKind],
		kind: &documents::SourceRevocationKind,
	) -> Result<()>;
	async fn epoch(&self) -> Result<Uuid>;
}

/// Authorizes the input of a learning call in a short transaction of its own, so
/// that no database transaction spans the model call (ADR 0234).
#[async_trait]
pub trait LearningSources: Send {
	/// Verify the Home, tenant, participant binding, provider version and write
	/// permission, and that the source is still current and may be disclosed.
	async fn authorize(
		&mut self,
		outside: &mut crate::OutsideTx,
		bank: &Bank,
		provider: &EntityRef,
		source: &Evidence,
	) -> Result<()>;
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Allowance {
	pub calls: usize,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Usage {
	pub tokens: usize,
	pub cost_micros: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Produced<T> {
	pub output: T,
	pub usage: Usage,
}

/// Entry roles resolve the exact Registry version; AgentModel uses the calling Run's pinned model.
/// Before external calls, reserve the supplied bounded allowance through the origin budget ledger.
#[async_trait]
pub trait MemoryModels: Send + Sync {
	/// Resolve an Agent role within the calling Run's pinned authority.
	fn resolve_model(&self, role: &RoleModel) -> Result<EntityRef> {
		match role {
			RoleModel::Entry(entry) => Ok(entry.clone()),
			RoleModel::AgentModel => Err(crate::Error::Internal(
				"this host does not implement the operation".into(),
			)),
		}
	}
	/// Extract facts with bounded existing `(slug, title)` topic hints from the
	/// target scope's current `INDEX.md` (ADR 0242). Hints are grouping keys only.
	#[allow(clippy::too_many_arguments)]
	async fn extract(
		&self,
		outside: &mut crate::OutsideTx,
		model: &EntityRef,
		text: &str,
		evidence: &[Evidence],
		mode: extraction::Mode,
		bounds: &Bounds,
		hints: &[aidash_domain::memory::dreaming::TopicHint],
		allowance: Allowance,
	) -> Result<Produced<extraction::Extraction>>;
}
