//! Application-layer orchestration for independent Dreaming Memory Reconciliation
//! (ADR 0252, ADR 0224). Model and source-freshness ports execute strictly outside
//! database transactions; persistence and `fences::admit` checks live in `server`.
use crate::Result;
use aidash_domain::memory::{
	documents::MemoryScope,
	reconciliation::{
		EpisodeFactRecord, JudgeBatchOutput, ValidatedBatch, VerifiedAmendmentRef, pair_key,
		validate_batch,
	},
};
use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Default cap on candidate pairs evaluated in one reconciliation job to prevent
/// quadratic blowup on large topics.
pub const DEFAULT_MAX_RECONCILIATION_PAIRS: usize = 32;

/// Input snapshot gathered in the read transaction before calling external ports.
#[derive(Debug, Clone)]
pub struct ReconciliationBatchInput {
	pub scope: MemoryScope,
	pub facts: Vec<EpisodeFactRecord>,
	pub amendments: Vec<VerifiedAmendmentRef>,
	pub pinned_fact_ids: BTreeSet<Uuid>,
	pub cached_unresolved: BTreeMap<String, String>,
	pub threshold_millionths: u32,
	pub max_pairs: usize,
}

/// Stage 2 canonical source freshness outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshnessStatus {
	/// No newer authoritative revision exists beyond what is already extracted.
	UpToDate,
	/// A newer revision exists and Phase 1 extraction has been queued; hold verdict.
	NewerVersionQueued {
		canonical_source_key: String,
		latest_revision: i64,
	},
}

#[async_trait]
pub trait ReconciliationJudge: Send + Sync {
	async fn judge_stage1(
		&self,
		scope: &MemoryScope,
		facts: &[EpisodeFactRecord],
		amendments: &[VerifiedAmendmentRef],
	) -> Result<JudgeBatchOutput>;
}

#[async_trait]
pub trait CanonicalFreshnessPort: Send + Sync {
	async fn ensure_latest(
		&self,
		scope: &MemoryScope,
		canonical_source_key: &str,
		max_extracted_revision: i64,
	) -> Result<FreshnessStatus>;
}

/// Pair deferred because Stage 2 queued extraction of a newer canonical source revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredPair {
	pub pair_key: String,
	pub first_topic: String,
	pub second_topic: String,
	pub canonical_source_key: String,
}

/// Complete output ready for fenced persistence in the write transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconciliationOutcome {
	pub validated: ValidatedBatch,
	pub unresolved_fingerprints: BTreeMap<String, String>,
	pub deferred_pairs: Vec<DeferredPair>,
	pub model_calls_used: usize,
}

/// Deterministic fingerprint over a pair of Episode Facts and their provenance so
/// any new source revision invalidates a cached `Unresolved` entry.
pub fn evaluated_fingerprint(first: &EpisodeFactRecord, second: &EpisodeFactRecord) -> String {
	let (a, b) = if first.fact_id <= second.fact_id {
		(first, second)
	} else {
		(second, first)
	};
	let payload = serde_json::json!({
		"a": {
			"id": a.fact_id,
			"effective_at": a.effective_at,
			"canonical": a.canonical_source_key,
			"sources": a.sources,
		},
		"b": {
			"id": b.fact_id,
			"effective_at": b.effective_at,
			"canonical": b.canonical_source_key,
			"sources": b.sources,
		}
	});
	aidash_domain::semantic::indexing::content_digest(&payload.to_string())
}

/// Select bounded, prioritized uncached pairs for Stage 1 evaluation.
/// Priority: (0) same canonical_source_key, (1) same topic + learning, (2) other.
pub fn select_candidate_pairs(
	facts: &[EpisodeFactRecord],
	cached_unresolved: &BTreeMap<String, String>,
	pinned_fact_ids: &BTreeSet<Uuid>,
	max_pairs: usize,
) -> Vec<(Uuid, Uuid)> {
	if facts.len() < 2 || max_pairs == 0 {
		return Vec::new();
	}
	let mut scored: Vec<(u8, Uuid, Uuid)> = Vec::new();
	for i in 0..facts.len() {
		for j in (i + 1)..facts.len() {
			let a = &facts[i];
			let b = &facts[j];
			if pinned_fact_ids.contains(&a.fact_id) && pinned_fact_ids.contains(&b.fact_id) {
				continue;
			}
			let key = pair_key(a.fact_id, b.fact_id);
			let fp = evaluated_fingerprint(a, b);
			if cached_unresolved
				.get(&key)
				.is_some_and(|cached| cached == &fp)
			{
				continue;
			}
			let priority = if a.canonical_source_key.is_some()
				&& a.canonical_source_key == b.canonical_source_key
			{
				0
			} else if a.topic == b.topic && a.learning == b.learning {
				1
			} else {
				2
			};
			let (first, second) = if a.fact_id <= b.fact_id {
				(a.fact_id, b.fact_id)
			} else {
				(b.fact_id, a.fact_id)
			};
			scored.push((priority, first, second));
		}
	}
	scored.sort();
	scored.truncate(max_pairs);
	scored.into_iter().map(|(_, a, b)| (a, b)).collect()
}

fn max_revision(fact: &EpisodeFactRecord) -> i64 {
	fact.sources
		.iter()
		.map(|s| s.source_revision)
		.max()
		.unwrap_or(1)
}

/// Execute Stage 1 comparison and Stage 2 canonical source freshness verification
/// outside any database transaction.
pub async fn execute_reconciliation(
	input: &ReconciliationBatchInput,
	judge: &dyn ReconciliationJudge,
	freshness: &dyn CanonicalFreshnessPort,
) -> Result<ReconciliationOutcome> {
	if input.facts.is_empty() || (input.facts.len() + input.amendments.len() < 2) {
		return Ok(ReconciliationOutcome::default());
	}
	let pairs = select_candidate_pairs(
		&input.facts,
		&input.cached_unresolved,
		&input.pinned_fact_ids,
		input.max_pairs,
	);
	if pairs.is_empty() && input.amendments.is_empty() {
		return Ok(ReconciliationOutcome::default());
	}

	let active_ids: BTreeSet<Uuid> = if !input.amendments.is_empty() {
		input.facts.iter().map(|f| f.fact_id).collect()
	} else {
		pairs.iter().flat_map(|(a, b)| [*a, *b]).collect()
	};
	let batch_facts: Vec<EpisodeFactRecord> = input
		.facts
		.iter()
		.filter(|f| active_ids.contains(&f.fact_id))
		.cloned()
		.collect();
	if batch_facts.is_empty() || (batch_facts.len() + input.amendments.len() < 2) {
		return Ok(ReconciliationOutcome::default());
	}

	let raw = judge
		.judge_stage1(&input.scope, &batch_facts, &input.amendments)
		.await?;
	let mut validated = validate_batch(
		&input.scope,
		&batch_facts,
		&input.amendments,
		&input.pinned_fact_ids,
		1,
		input.threshold_millionths,
		raw,
	)?;

	let by_id: BTreeMap<Uuid, &EpisodeFactRecord> =
		batch_facts.iter().map(|f| (f.fact_id, f)).collect();

	// Stage 2: Check canonical source freshness for any canonical_source_key
	// involved in a Supersede verdict (blocks stale v2 verdicts when v3 is live)
	// or an Unresolved pair (queues Phase 1 extraction of the newer version).
	let mut keys_to_check = BTreeMap::<String, i64>::new();
	for s in &validated.supersessions {
		for fid in [s.winner_fact_id, s.loser_fact_id] {
			if let Some(fact) = by_id.get(&fid)
				&& let Some(key) = &fact.canonical_source_key
			{
				let rev = max_revision(fact);
				keys_to_check
					.entry(key.clone())
					.and_modify(|r| *r = (*r).max(rev))
					.or_insert(rev);
			}
		}
	}
	for u in &validated.unresolved {
		for fid in [u.first_fact_id, u.second_fact_id] {
			if let Some(fact) = by_id.get(&fid)
				&& let Some(key) = &fact.canonical_source_key
			{
				let rev = max_revision(fact);
				keys_to_check
					.entry(key.clone())
					.and_modify(|r| *r = (*r).max(rev))
					.or_insert(rev);
			}
		}
	}

	let mut stale_keys = BTreeSet::<String>::new();
	for (key, rev) in keys_to_check {
		if matches!(
			freshness.ensure_latest(&input.scope, &key, rev).await?,
			FreshnessStatus::NewerVersionQueued { .. }
		) {
			stale_keys.insert(key);
		}
	}

	let mut deferred_pairs = Vec::new();
	if !stale_keys.is_empty() {
		let mut kept_supersessions = Vec::with_capacity(validated.supersessions.len());
		for s in validated.supersessions {
			let stale_key = [s.winner_fact_id, s.loser_fact_id]
				.into_iter()
				.filter_map(|id| by_id.get(&id).and_then(|f| f.canonical_source_key.as_ref()))
				.find(|k| stale_keys.contains(*k))
				.cloned();
			if let Some(key) = stale_key {
				deferred_pairs.push(DeferredPair {
					pair_key: pair_key(s.winner_fact_id, s.loser_fact_id),
					first_topic: s.winner_topic,
					second_topic: s.loser_topic,
					canonical_source_key: key,
				});
			} else {
				kept_supersessions.push(s);
			}
		}
		validated.supersessions = kept_supersessions;

		let mut kept_unresolved = Vec::with_capacity(validated.unresolved.len());
		for u in validated.unresolved {
			let stale_key = [u.first_fact_id, u.second_fact_id]
				.into_iter()
				.filter_map(|id| by_id.get(&id).and_then(|f| f.canonical_source_key.as_ref()))
				.find(|k| stale_keys.contains(*k))
				.cloned();
			if let Some(key) = stale_key {
				deferred_pairs.push(DeferredPair {
					pair_key: u.pair_key,
					first_topic: u.first_topic,
					second_topic: u.second_topic,
					canonical_source_key: key,
				});
			} else {
				kept_unresolved.push(u);
			}
		}
		validated.unresolved = kept_unresolved;
	}

	let mut unresolved_fingerprints = BTreeMap::new();
	for u in &validated.unresolved {
		if let (Some(a), Some(b)) = (by_id.get(&u.first_fact_id), by_id.get(&u.second_fact_id)) {
			unresolved_fingerprints.insert(u.pair_key.clone(), evaluated_fingerprint(a, b));
		}
	}

	Ok(ReconciliationOutcome {
		validated,
		unresolved_fingerprints,
		deferred_pairs,
		model_calls_used: 1,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::memory::{
		Learning,
		documents::{PersonalOwner, ProvenanceRef},
		reconciliation::{DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS, ModelDecision, ReasonCode},
	};
	use chrono::{DateTime, Duration};
	use std::sync::atomic::{AtomicUsize, Ordering};

	struct StubJudge {
		calls: AtomicUsize,
		output: JudgeBatchOutput,
	}

	#[async_trait]
	impl ReconciliationJudge for StubJudge {
		async fn judge_stage1(
			&self,
			_scope: &MemoryScope,
			_facts: &[EpisodeFactRecord],
			_amendments: &[VerifiedAmendmentRef],
		) -> Result<JudgeBatchOutput> {
			self.calls.fetch_add(1, Ordering::SeqCst);
			Ok(self.output.clone())
		}
	}

	struct StubFreshness {
		stale_key: Option<String>,
	}

	#[async_trait]
	impl CanonicalFreshnessPort for StubFreshness {
		async fn ensure_latest(
			&self,
			_scope: &MemoryScope,
			canonical_source_key: &str,
			max_extracted_revision: i64,
		) -> Result<FreshnessStatus> {
			if self.stale_key.as_deref() == Some(canonical_source_key) {
				Ok(FreshnessStatus::NewerVersionQueued {
					canonical_source_key: canonical_source_key.into(),
					latest_revision: max_extracted_revision + 1,
				})
			} else {
				Ok(FreshnessStatus::UpToDate)
			}
		}
	}

	fn fact(id: u128, text: &str, secs: i64, canonical: Option<&str>) -> EpisodeFactRecord {
		let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
		EpisodeFactRecord {
			fact_id: Uuid::from_u128(id),
			document_id: Uuid::from_u128(id + 100),
			topic: "topics/a.md".into(),
			text: text.into(),
			learning: Learning::Fact,
			occurred: None,
			effective_at: DateTime::from_timestamp(1_766_000_000, 0).unwrap()
				+ Duration::seconds(secs),
			source_kind: "drive".into(),
			canonical_source_key: canonical.map(str::to_owned),
			origin_node: None,
			scope,
			case_id: Uuid::from_u128(id + 200),
			run_id: None,
			sources: BTreeSet::from([ProvenanceRef {
				source_id: Uuid::from_u128(id + 300),
				source_revision: 1,
				grant_id: None,
			}]),
		}
	}

	#[tokio::test]
	async fn cached_unresolved_pair_skips_model_call_until_fingerprint_changes() {
		let f1 = fact(1, "v1", 0, Some("drive:spec"));
		let f2 = fact(2, "v2", 60, Some("drive:spec"));
		let key = pair_key(f1.fact_id, f2.fact_id);
		let fp = evaluated_fingerprint(&f1, &f2);
		let judge = StubJudge {
			calls: AtomicUsize::new(0),
			output: JudgeBatchOutput::default(),
		};
		let freshness = StubFreshness { stale_key: None };
		let input = ReconciliationBatchInput {
			scope: f1.scope.clone(),
			facts: vec![f1, f2],
			amendments: vec![],
			pinned_fact_ids: BTreeSet::new(),
			cached_unresolved: BTreeMap::from([(key, fp)]),
			threshold_millionths: DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			max_pairs: DEFAULT_MAX_RECONCILIATION_PAIRS,
		};
		let out = execute_reconciliation(&input, &judge, &freshness)
			.await
			.unwrap();
		assert_eq!(out.model_calls_used, 0);
		assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn stage2_newer_canonical_version_holds_stale_v2_supersession() {
		let f1 = fact(1, "timeout 30s", 0, Some("drive:spec"));
		let f2 = fact(2, "timeout 60s", 60, Some("drive:spec"));
		let judge = StubJudge {
			calls: AtomicUsize::new(0),
			output: JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: f2.fact_id,
					loser_fact_id: f1.fact_id,
					reason_code: ReasonCode::NewerSourceRevision,
					confidence_millionths: 950_000,
					loser_conditions: vec![],
				}],
			},
		};
		let freshness = StubFreshness {
			stale_key: Some("drive:spec".into()),
		};
		let input = ReconciliationBatchInput {
			scope: f1.scope.clone(),
			facts: vec![f1, f2],
			amendments: vec![],
			pinned_fact_ids: BTreeSet::new(),
			cached_unresolved: BTreeMap::new(),
			threshold_millionths: DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			max_pairs: DEFAULT_MAX_RECONCILIATION_PAIRS,
		};
		let out = execute_reconciliation(&input, &judge, &freshness)
			.await
			.unwrap();
		assert_eq!(out.model_calls_used, 1);
		assert!(out.validated.supersessions.is_empty());
		assert_eq!(out.deferred_pairs.len(), 1);
		assert_eq!(out.deferred_pairs[0].canonical_source_key, "drive:spec");
	}
}
