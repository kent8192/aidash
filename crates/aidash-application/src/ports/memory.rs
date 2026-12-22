//! Authority-scoped memory operations. Database adapters own atomicity and live policy locks.
use crate::Result;
use aidash_domain::{memory::*, registry::EntityRef};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub mod objects;
pub mod offloads;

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
	fn require_serving(&self) -> Result<()>;
	/// The withdrawals of each of these sources, in their order, from one read of
	/// the ledger. A source without any has an empty list.
	fn withdrawals(
		&self,
		sources: &BTreeSet<Uuid>,
	) -> Result<BTreeMap<Uuid, Vec<documents::SourceRevocationKind>>>;
	async fn withdraw(
		&self,
		source: Uuid,
		prior: &[documents::SourceRevocationKind],
		kind: &documents::SourceRevocationKind,
	) -> Result<()>;
	fn epoch(&self) -> Result<Uuid>;
	/// Every canonical read also checks the independently retained body fence.
	/// A database rewind or uncertain commit cannot be served with an open epoch.
	fn require_current(&self, unit: &Unit) -> Result<()>;
	async fn observe_many(&self, units: &[Unit]) -> Result<()>;
}

/// A snapshot contains only currently readable units and fully resolved source revisions.
#[derive(Debug, Clone)]
pub struct Snapshot {
	pub units: Vec<Unit>,
	/// Disposable edges are separate from canonical unit content/digests.
	pub graph: Vec<graph::Edge>,
	pub authority_revision: String,
}

/// Input to the adapter's ranked keyword search.
pub enum KeywordQuery<'a> {
	Text(&'a str),
	/// Match any of these terms literally, including words used as operators.
	Any(&'a [&'a str]),
}

#[async_trait]
pub trait MemoryScope: Send {
	/// Verify the Home, tenant, participant binding, provider version and requested action.
	async fn authorize(&mut self, bank: &Bank, provider: &EntityRef, action: &str) -> Result<()>;
	async fn snapshot(&mut self, bank: &Bank, limit: usize) -> Result<Snapshot>;
	/// Recall-only filtering; maintenance and evidence keep the complete visible snapshot.
	async fn recall_snapshot(&mut self, bank: &Bank, limit: usize) -> Result<Snapshot> {
		self.snapshot(bank, limit).await
	}
	/// Inspect an exact Unit, even if it is outside the first page.
	async fn lookup_snapshot(&mut self, bank: &Bank, id: Uuid, limit: usize) -> Result<Snapshot> {
		let mut snapshot = self.recall_snapshot(bank, limit).await?;
		snapshot.units.retain(|unit| unit.id == id);
		Ok(snapshot)
	}
	/// Restrict currently authorized results by their verified source associations.
	async fn filter_sources(
		&mut self,
		units: &[Unit],
		filter: &SourceFilter,
	) -> Result<std::collections::BTreeSet<Uuid>> {
		if filter.run.is_some() || filter.user.is_some() {
			return Err(crate::Error::Forbidden);
		}
		Ok(units
			.iter()
			.filter(|unit| filter.thread.is_none_or(|id| unit.bank.thread == id))
			.map(|unit| unit.id)
			.collect())
	}
	/// Independently bounded and explicitly authorized dormant-only snapshot.
	async fn dormant_snapshot(&mut self, _bank: &Bank, _limit: usize) -> Result<Snapshot> {
		Err(crate::Error::Forbidden)
	}
	/// Capture active and Dormant membership in one retention snapshot. Each
	/// partition is independently bounded by limit; the graph covers the union.
	/// Adapters without explicit Dormant authority must fail closed.
	async fn recall_including_dormant_snapshot(
		&mut self,
		_bank: &Bank,
		_limit: usize,
	) -> Result<Snapshot> {
		Err(crate::Error::Forbidden)
	}
	async fn retention_scores(
		&mut self,
		_bank: &Bank,
		_units: &[Unit],
	) -> Result<std::collections::BTreeMap<Uuid, f64>> {
		Ok(std::collections::BTreeMap::new())
	}
	/// Identify authorized corrections within the already selected recall candidates.
	async fn corrections(&mut self, _units: &[Unit]) -> Result<std::collections::BTreeSet<Uuid>> {
		Ok(std::collections::BTreeSet::new())
	}
	/// Current-generation embedding vectors of already authorized Units, for diversification.
	/// A Unit whose vector is missing or stale is omitted; callers must treat that as
	/// "diversification skipped for this Unit", never as an error or a reason to drop it.
	async fn vectors(
		&mut self,
		_bank: &Bank,
		_units: &[Unit],
	) -> Result<std::collections::BTreeMap<Uuid, Vec<f32>>> {
		Ok(std::collections::BTreeMap::new())
	}
	/// Successful support selection reactivates recall state in the owning transaction.
	async fn reactivate_support(&mut self, _bank: &Bank, _units: &[Unit]) -> Result<()> {
		Ok(())
	}
	/// Commit what this scope has read and done, and hold no database
	/// transaction until [`Self::reenter`]. The engine calls it right before a
	/// model or embedding provider call, which can wait minutes (ADR 0224).
	/// The defaults suit a scope that holds no transaction, such as a test's.
	async fn leave(&mut self) -> Result<()> {
		Ok(())
	}
	/// Return after the provider call: reopen the authority, retake the write
	/// locks and confirm the work is still this caller's. Everything the
	/// scope publishes afterwards is checked against rows as they are now.
	async fn reenter(&mut self) -> Result<()> {
		Ok(())
	}
	/// Recheck current source revisions, disclosure and deletion fences, including remote Home receipts.
	async fn current(&mut self, bank: &Bank, evidence: &[Evidence]) -> Result<()>;
	/// Must atomically reauthorize, compare revisions, check evidence, fence dependents,
	/// enforce bank storage caps and persist exact-request idempotency + unit history.
	/// An identical replay returns the original result. A changed request with the same ID fails.
	async fn mutate(&mut self, mutation: &Mutation, bounds: &Bounds) -> Result<Vec<Unit>>;
	/// Persist candidates without admitting them. Only complete, opted-in eligible Runs pass here.
	async fn propose(
		&mut self,
		bank: &Bank,
		run: &Evidence,
		candidates: &[Content],
		bounds: &Bounds,
	) -> Result<Vec<Candidate>>;
	/// Review and mutation share one authority transaction. No model can call this admission port.
	async fn review(
		&mut self,
		candidate: Uuid,
		expected_revision: i64,
		mutation: Option<&Mutation>,
		bounds: &Bounds,
	) -> Result<Option<Unit>>;
	/// Explicit disclosure-checked copy, preserving exact source lineage and invalidation dependencies.
	async fn publish(
		&mut self,
		source: &Evidence,
		mutation: &Mutation,
		bounds: &Bounds,
	) -> Result<Vec<Unit>>;
	/// Return IDs within the authorized snapshot, never an unfiltered search result.
	async fn semantic(
		&mut self,
		bank: &Bank,
		model: &EntityRef,
		text: &str,
		allowed: &[Uuid],
		limit: usize,
		allowance: Allowance,
	) -> Result<Produced<Vec<Uuid>>>;
	/// Search by meaning with the embedding of the bank's Thread semantic
	/// index. `None` when that Thread has no enabled index. Only Units whose
	/// current revision is already embedded can match; the rest stay
	/// reachable by keyword (#1123).
	async fn thread_semantic(
		&mut self,
		_bank: &Bank,
		_text: &str,
		_allowed: &[Uuid],
		_limit: usize,
		_allowance: Allowance,
	) -> Result<Option<Produced<Vec<Uuid>>>> {
		Ok(None)
	}
	async fn keyword(
		&mut self,
		bank: &Bank,
		query: KeywordQuery<'_>,
		allowed: &[Uuid],
		limit: usize,
	) -> Result<Vec<Uuid>>;
	/// Revalidate authorization and each selected Unit's exact revision and content provenance.
	/// Evidence contains selected Unit roots only; validate each root's content with its
	/// admitted graph bound, then stage those roots until the complete delivery succeeds.
	/// Failed recall/reflection or combined context must not persist read dependencies.
	/// A policy change requires a retry.
	async fn deliver(
		&mut self,
		bank: &Bank,
		authority_revision: &str,
		evidence: &[Evidence],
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

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReflectStep {
	Recall { query: RecallQuery },
	Read { id: Uuid, revision: i64 },
	Answer { reflection: Reflection },
}

/// Entry roles resolve the exact Registry version; AgentModel uses the calling Run's pinned model.
/// Before external calls, reserve the supplied bounded allowance through the origin budget ledger.
#[async_trait]
pub trait MemoryModels: Send + Sync {
	/// Resolve an Agent role within the calling Run's pinned authority.
	fn resolve_model(&self, role: &RoleModel) -> Result<EntityRef> {
		match role {
			RoleModel::Entry(entry) => Ok(entry.clone()),
			RoleModel::AgentModel => Err(crate::Error::Forbidden),
		}
	}
	/// Resolve the exact reranker binding before reserving a provider call.
	/// Local rerankers receive zero allowance and must report zero usage.
	fn reranker_uses_model(&self, model: &EntityRef) -> Result<bool>;
	/// Select semantically equivalent/related support without dropping mandatory
	/// facts or conflicts. Return only supplied exact Unit evidence identities.
	async fn consolidate(
		&self,
		model: &EntityRef,
		mandatory: &[Unit],
		candidates: &[Unit],
		bounds: &Bounds,
		allowance: Allowance,
	) -> Result<Produced<Vec<Evidence>>>;
	async fn extract(
		&self,
		model: &EntityRef,
		text: &str,
		evidence: &[Evidence],
		mode: extraction::Mode,
		bounds: &Bounds,
		allowance: Allowance,
	) -> Result<Produced<extraction::Extraction>>;
	/// Extract facts with bounded existing `(slug, title)` topic hints from the
	/// target scope's current `INDEX.md` (ADR 0242). Hints are grouping keys only.
	async fn extract_with_hints(
		&self,
		model: &EntityRef,
		text: &str,
		evidence: &[Evidence],
		mode: extraction::Mode,
		bounds: &Bounds,
		hints: &[aidash_domain::memory::dreaming::TopicHint],
		allowance: Allowance,
	) -> Result<Produced<extraction::Extraction>> {
		let _ = hints;
		self.extract(model, text, evidence, mode, bounds, allowance)
			.await
	}
	async fn derive(
		&self,
		model: &EntityRef,
		kind: Kind,
		mental_model: Option<&MentalModel>,
		units: &[Unit],
		bounds: &Bounds,
		allowance: Allowance,
	) -> Result<Produced<Content>>;
	async fn rerank(
		&self,
		model: &EntityRef,
		query: &str,
		units: &[Unit],
		allowance: Allowance,
	) -> Result<Produced<Vec<(Uuid, f64)>>>;
	async fn reflect(
		&self,
		model: &EntityRef,
		query: &str,
		context: &[Unit],
		bounds: &Bounds,
		allowance: Allowance,
	) -> Result<Produced<ReflectStep>>;
	/// Count the entire serialized contribution, including labels, revisions and provenance.
	async fn tokens(&self, tokenizer: &EntityRef, envelope: &str) -> Result<usize>;
}
