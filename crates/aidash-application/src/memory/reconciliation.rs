//! Application-layer orchestration for independent Dreaming Memory Reconciliation
//! (ADR 0262, ADR 0224). Model and source-freshness ports execute strictly outside
//! database transactions; persistence and `fences::admit` checks live in `server`.
use crate::{OutsideTx, Result};
use aidash_domain::{
	memory::{
		documents::MemoryScope,
		reconciliation::{
			EpisodeFactRecord, JudgeBatchOutput, ReasonCode, ValidatedBatch, VerifiedAmendmentRef,
			pair_key, validate_batch,
		},
	},
	semantic::indexing::content_digest,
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
	/// Pairs that the judge left open, with the fingerprint it saw.
	pub cached_unresolved: BTreeMap<String, String>,
	/// Pairs with a verdict or counter-evidence in force.
	pub resolved_pairs: BTreeSet<String>,
	pub threshold_millionths: u32,
	pub max_pairs: usize,
}

/// Stage 2 canonical source freshness outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshnessStatus {
	/// The newest readable revision of the source has been extracted.
	UpToDate,
	/// A newer revision exists and its Phase 1 extraction is queued; hold verdict.
	NewerVersionQueued {
		canonical_source_key: String,
		latest_revision: i64,
	},
	/// A newer revision exists, but nothing can extract it now. The verdict is
	/// held as well, because it would rest on a replaced text.
	NewerVersionNotExtracted {
		canonical_source_key: String,
		latest_revision: i64,
	},
}

#[async_trait]
pub trait ReconciliationJudge: Send + Sync {
	async fn judge_stage1(
		&self,
		outside: &mut OutsideTx,
		scope: &MemoryScope,
		facts: &[EpisodeFactRecord],
		amendments: &[VerifiedAmendmentRef],
	) -> Result<JudgeBatchOutput>;
}

#[async_trait]
pub trait CanonicalFreshnessPort: Send + Sync {
	async fn ensure_latest(
		&self,
		outside: &mut OutsideTx,
		scope: &MemoryScope,
		canonical_source_key: &str,
	) -> Result<FreshnessStatus>;
}

/// A pair that keeps no verdict: the judge left it open, or a newer source
/// revision has to be extracted first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPair {
	pub pair_key: String,
	pub fingerprint: String,
	pub first_topic: String,
	pub first_document_id: Uuid,
	pub second_topic: String,
	pub second_document_id: Uuid,
	pub reason_code: ReasonCode,
	pub stage: u8,
}

/// Complete output ready for fenced persistence in the write transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconciliationOutcome {
	pub validated: ValidatedBatch,
	pub unresolved: Vec<OpenPair>,
	pub deferred: Vec<OpenPair>,
	pub model_calls_used: usize,
}

/// One side of a pair: an Episode Fact, or a Verified amendment that a fact may
/// contradict.
#[derive(Clone, Copy)]
enum Member<'a> {
	Fact(&'a EpisodeFactRecord),
	Amendment(&'a VerifiedAmendmentRef),
}
impl<'a> Member<'a> {
	fn id(self) -> Uuid {
		match self {
			Self::Fact(f) => f.fact_id,
			Self::Amendment(a) => a.amendment_id,
		}
	}
	fn document(self) -> Uuid {
		match self {
			Self::Fact(f) => f.document_id,
			Self::Amendment(a) => a.document_id,
		}
	}
	fn topic(self) -> &'a str {
		match self {
			Self::Fact(f) => &f.topic,
			Self::Amendment(a) => &a.topic,
		}
	}
	fn fact(self) -> Option<&'a EpisodeFactRecord> {
		match self {
			Self::Fact(f) => Some(f),
			Self::Amendment(_) => None,
		}
	}
	fn canonical(self) -> Option<&'a str> {
		self.fact()?.canonical_source_key.as_deref()
	}
	/// Changes with everything the judge sees of this side or its provenance.
	fn digest(self) -> String {
		let payload = match self {
			Self::Fact(f) => serde_json::json!({
				"id": f.fact_id,
				"effective_at": f.effective_at,
				"canonical": f.canonical_source_key,
				"sources": f.sources,
			}),
			Self::Amendment(a) => serde_json::json!({
				"id": a.amendment_id,
				"wording": a.wording,
				"applicability": a.applicability,
			}),
		};
		content_digest(&payload.to_string())
	}
}

/// A pair in the order of its IDs.
struct Pair<'a> {
	key: String,
	fingerprint: String,
	members: [Member<'a>; 2],
}
impl<'a> Pair<'a> {
	fn canonical_keys(&self) -> impl Iterator<Item = &'a str> + use<'a> {
		self.members.into_iter().filter_map(Member::canonical)
	}
	fn open(&self, reason_code: ReasonCode, stage: u8) -> OpenPair {
		let [first, second] = self.members;
		OpenPair {
			pair_key: self.key.clone(),
			fingerprint: self.fingerprint.clone(),
			first_topic: first.topic().to_owned(),
			first_document_id: first.document(),
			second_topic: second.topic().to_owned(),
			second_document_id: second.document(),
			reason_code,
			stage,
		}
	}
}

/// Select bounded, prioritized pairs that need the judge. A pair whose source
/// is in `stale` waits for the extraction of the newer revision.
/// Priority: (0) same canonical source, (1) same topic, and between two facts
/// the same learning, (2) other.
fn select_pairs<'a>(input: &'a ReconciliationBatchInput, stale: &BTreeSet<&str>) -> Vec<Pair<'a>> {
	let members: Vec<(Member<'a>, String)> = (input.facts.iter().map(Member::Fact))
		.chain(input.amendments.iter().map(Member::Amendment))
		.map(|member| (member, member.digest()))
		.collect();
	let mut scored = Vec::new();
	for (i, (fact, fact_digest)) in members.iter().enumerate().take(input.facts.len()) {
		let Some(a) = fact.fact() else { continue };
		for (other, other_digest) in &members[i + 1..] {
			let sides = [fact, other];
			if (sides.iter())
				.filter_map(|m| m.canonical())
				.any(|key| stale.contains(key))
			{
				continue;
			}
			let priority = match other.fact() {
				Some(b)
					if input.pinned_fact_ids.contains(&a.fact_id)
						&& input.pinned_fact_ids.contains(&b.fact_id) =>
				{
					continue;
				}
				Some(b)
					if a.canonical_source_key.is_some()
						&& a.canonical_source_key == b.canonical_source_key =>
				{
					0
				}
				Some(b) if a.topic == b.topic && a.learning == b.learning => 1,
				None if a.topic == other.topic() => 1,
				_ => 2,
			};
			let key = pair_key(fact.id(), other.id());
			if input.resolved_pairs.contains(&key) {
				continue;
			}
			let (members, fingerprint) = if fact.id() <= other.id() {
				([*fact, *other], format!("{fact_digest}:{other_digest}"))
			} else {
				([*other, *fact], format!("{other_digest}:{fact_digest}"))
			};
			if input.cached_unresolved.get(&key) == Some(&fingerprint) {
				continue;
			}
			scored.push((
				priority,
				Pair {
					key,
					fingerprint,
					members,
				},
			));
		}
	}
	scored.sort_by(|(p, a), (q, b)| (p, &a.key).cmp(&(q, &b.key)));
	scored.truncate(input.max_pairs);
	scored.into_iter().map(|(_, pair)| pair).collect()
}

/// Whether a newer revision of this source exists than the one extracted.
async fn is_stale(
	outside: &mut OutsideTx,
	input: &ReconciliationBatchInput,
	freshness: &dyn CanonicalFreshnessPort,
	key: &str,
) -> Result<bool> {
	let status = freshness.ensure_latest(outside, &input.scope, key).await?;
	Ok(!matches!(status, FreshnessStatus::UpToDate))
}

/// Execute Stage 1 comparison and Stage 2 canonical source freshness verification
/// outside any database transaction.
pub async fn execute_reconciliation(
	outside: &mut OutsideTx,
	input: &ReconciliationBatchInput,
	judge: &dyn ReconciliationJudge,
	freshness: &dyn CanonicalFreshnessPort,
) -> Result<ReconciliationOutcome> {
	let mut outcome = ReconciliationOutcome::default();
	// Freshness first: a verdict on a replaced text would be paid for and thrown
	// away. What waits for an extraction makes room for other pairs.
	let mut checked = BTreeSet::new();
	let mut stale = BTreeSet::new();
	let check_limit = input.max_pairs.saturating_mul(4);
	let pairs = loop {
		let mut pairs = select_pairs(input, &stale);
		let mut found = false;
		for key in pairs.iter().flat_map(Pair::canonical_keys) {
			if checked.len() < check_limit
				&& checked.insert(key)
				&& is_stale(outside, input, freshness, key).await?
			{
				stale.insert(key);
				found = true;
			}
		}
		outcome.deferred.extend(
			(pairs.iter())
				.filter(|pair| pair.canonical_keys().any(|key| stale.contains(key)))
				.map(|pair| pair.open(ReasonCode::NewerSourceRevision, 2)),
		);
		if !found {
			// Sources beyond the limit wait for the next sweep.
			pairs.retain(|pair| pair.canonical_keys().all(|key| checked.contains(key)));
			break pairs;
		}
	};
	if pairs.is_empty() {
		return Ok(outcome);
	}

	let selected: BTreeSet<Uuid> = (pairs.iter())
		.flat_map(|pair| pair.members.map(Member::id))
		.collect();
	let facts: Vec<EpisodeFactRecord> = (input.facts.iter())
		.filter(|f| selected.contains(&f.fact_id))
		.cloned()
		.collect();
	let amendments: Vec<VerifiedAmendmentRef> = (input.amendments.iter())
		.filter(|a| selected.contains(&a.amendment_id))
		.cloned()
		.collect();
	let raw = judge
		.judge_stage1(outside, &input.scope, &facts, &amendments)
		.await?;
	outcome.model_calls_used = 1;
	let mut validated = validate_batch(
		&input.scope,
		&facts,
		&amendments,
		&input.pinned_fact_ids,
		1,
		input.threshold_millionths,
		raw,
	)?;

	// A newer revision can arrive while the model works. Its verdicts wait too.
	let mut late = BTreeSet::new();
	for key in (facts.iter())
		.filter_map(|f| f.canonical_source_key.as_deref())
		.collect::<BTreeSet<_>>()
	{
		if is_stale(outside, input, freshness, key).await? {
			late.insert(key);
		}
	}
	let held: BTreeSet<Uuid> = (facts.iter())
		.filter(|f| (f.canonical_source_key.as_deref()).is_some_and(|key| late.contains(key)))
		.map(|f| f.fact_id)
		.collect();
	validated
		.supersessions
		.retain(|s| !held.contains(&s.winner_fact_id) && !held.contains(&s.loser_fact_id));
	validated
		.counter_evidence
		.retain(|c| !held.contains(&c.fact_id));

	let decided: BTreeSet<String> = (validated.supersessions.iter())
		.map(|s| pair_key(s.winner_fact_id, s.loser_fact_id))
		.chain((validated.counter_evidence.iter()).map(|c| pair_key(c.amendment_id, c.fact_id)))
		.collect();
	let reasons: BTreeMap<&str, ReasonCode> = (validated.unresolved.iter())
		.map(|u| (u.pair_key.as_str(), u.reason_code))
		.collect();
	for pair in &pairs {
		if pair.members.iter().any(|m| held.contains(&m.id())) {
			outcome
				.deferred
				.push(pair.open(ReasonCode::NewerSourceRevision, 2));
		} else if !decided.contains(&pair.key) {
			// Silence is an answer too. Without it every sweep would ask again.
			let reason = reasons.get(pair.key.as_str()).copied();
			outcome
				.unresolved
				.push(pair.open(reason.unwrap_or(ReasonCode::InsufficientEvidence), 1));
		}
	}
	outcome.validated = validated;
	Ok(outcome)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::memory::{
		Learning,
		documents::{PersonalOwner, ProvenanceRef},
		reconciliation::{DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS, ModelDecision},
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
			_outside: &mut OutsideTx,
			_scope: &MemoryScope,
			_facts: &[EpisodeFactRecord],
			_amendments: &[VerifiedAmendmentRef],
		) -> Result<JudgeBatchOutput> {
			self.calls.fetch_add(1, Ordering::SeqCst);
			Ok(self.output.clone())
		}
	}

	/// Answers "stale" for one key, from the given check on.
	struct StubFreshness {
		stale_key: Option<String>,
		from_check: usize,
		checks: AtomicUsize,
	}
	impl StubFreshness {
		fn new(stale_key: Option<&str>, from_check: usize) -> Self {
			Self {
				stale_key: stale_key.map(str::to_owned),
				from_check,
				checks: AtomicUsize::new(0),
			}
		}
	}

	#[async_trait]
	impl CanonicalFreshnessPort for StubFreshness {
		async fn ensure_latest(
			&self,
			_outside: &mut OutsideTx,
			_scope: &MemoryScope,
			canonical_source_key: &str,
		) -> Result<FreshnessStatus> {
			if self.stale_key.as_deref() == Some(canonical_source_key)
				&& self.checks.fetch_add(1, Ordering::SeqCst) >= self.from_check
			{
				Ok(FreshnessStatus::NewerVersionQueued {
					canonical_source_key: canonical_source_key.into(),
					latest_revision: 2,
				})
			} else {
				Ok(FreshnessStatus::UpToDate)
			}
		}
	}

	fn judge(decisions: Vec<ModelDecision>) -> StubJudge {
		StubJudge {
			calls: AtomicUsize::new(0),
			output: JudgeBatchOutput { decisions },
		}
	}

	async fn run(
		input: &ReconciliationBatchInput,
		judge: &StubJudge,
		freshness: &StubFreshness,
	) -> Result<ReconciliationOutcome> {
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside| execute_reconciliation(outside, input, judge, freshness).await,
		))
		.await
	}

	fn input(facts: Vec<EpisodeFactRecord>) -> ReconciliationBatchInput {
		ReconciliationBatchInput {
			scope: facts[0].scope.clone(),
			facts,
			amendments: vec![],
			pinned_fact_ids: BTreeSet::new(),
			cached_unresolved: BTreeMap::new(),
			resolved_pairs: BTreeSet::new(),
			threshold_millionths: DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			max_pairs: DEFAULT_MAX_RECONCILIATION_PAIRS,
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
	async fn a_pair_without_a_decision_is_asked_once_until_its_evidence_changes() {
		let judge = judge(vec![]);
		let freshness = StubFreshness::new(None, 0);
		let mut input = input(vec![
			fact(1, "v1", 0, Some("drive:spec")),
			fact(2, "v2", 60, Some("drive:spec")),
		]);
		input.amendments = vec![VerifiedAmendmentRef {
			amendment_id: Uuid::from_u128(9),
			document_id: Uuid::from_u128(109),
			topic: "topics/a.md".into(),
			wording: "Keep v1".into(),
			applicability: "always".into(),
		}];
		let out = run(&input, &judge, &freshness).await.unwrap();
		// The silent pair of facts, and each fact with the amendment.
		assert_eq!(out.unresolved.len(), 3);
		assert!((out.unresolved.iter()).all(|p| p.reason_code == ReasonCode::InsufficientEvidence));
		input.cached_unresolved = (out.unresolved.into_iter())
			.map(|p| (p.pair_key, p.fingerprint))
			.collect();
		let out = run(&input, &judge, &freshness).await.unwrap();
		assert_eq!(out, ReconciliationOutcome::default());
		assert_eq!(judge.calls.load(Ordering::SeqCst), 1);

		let mut newer = input.facts[0].sources.pop_first().unwrap();
		newer.source_revision = 2;
		input.facts[0].sources.insert(newer);
		let out = run(&input, &judge, &freshness).await.unwrap();
		assert_eq!((out.model_calls_used, out.unresolved.len()), (1, 2));
	}

	#[tokio::test]
	async fn a_pair_with_a_verdict_in_force_is_not_asked_again() {
		let judge = judge(vec![]);
		let mut input = input(vec![fact(1, "v1", 0, None), fact(2, "v2", 60, None)]);
		input.resolved_pairs = BTreeSet::from([pair_key(Uuid::from_u128(1), Uuid::from_u128(2))]);
		let out = run(&input, &judge, &StubFreshness::new(None, 0))
			.await
			.unwrap();
		assert_eq!(out, ReconciliationOutcome::default());
		assert_eq!(judge.calls.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn a_newer_source_version_holds_its_pairs_and_makes_room_for_others() {
		let decision = |winner: u128, loser: u128| ModelDecision::Supersede {
			winner_fact_id: Uuid::from_u128(winner),
			loser_fact_id: Uuid::from_u128(loser),
			reason_code: ReasonCode::NewerSourceRevision,
			confidence_millionths: 950_000,
			loser_conditions: vec![],
		};
		let spec = || {
			vec![
				fact(1, "timeout 30s", 0, Some("drive:spec")),
				fact(2, "timeout 60s", 60, Some("drive:spec")),
			]
		};
		// Only the stale pair: no model call at all.
		let idle = judge(vec![decision(2, 1)]);
		let stale = StubFreshness::new(Some("drive:spec"), 0);
		let out = run(&input(spec()), &idle, &stale).await.unwrap();
		assert_eq!((out.model_calls_used, out.deferred.len()), (0, 1));
		assert_eq!(idle.calls.load(Ordering::SeqCst), 0);

		// The stale pair has the best priority, but leaves its place to another.
		let other = judge(vec![decision(4, 3)]);
		let mut facts = spec();
		facts.extend([fact(3, "old", 0, None), fact(4, "new", 60, None)]);
		let mut one = input(facts);
		one.max_pairs = 1;
		let out = run(&one, &other, &StubFreshness::new(Some("drive:spec"), 0))
			.await
			.unwrap();
		assert_eq!(out.model_calls_used, 1);
		assert_eq!(out.validated.supersessions.len(), 1);
		assert_eq!(out.deferred.len(), 1);

		// The newer version arrives while the model works.
		let raced = judge(vec![decision(2, 1)]);
		let late = StubFreshness::new(Some("drive:spec"), 1);
		let out = run(&input(spec()), &raced, &late).await.unwrap();
		assert_eq!(out.model_calls_used, 1);
		assert!(out.validated.supersessions.is_empty() && out.unresolved.is_empty());
		assert_eq!(out.deferred.len(), 1);
		assert_eq!(out.deferred[0].stage, 2);
	}
}
