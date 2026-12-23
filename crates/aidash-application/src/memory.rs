//! Native retain/recall/derived-memory/reflect orchestration adapted from Hindsight.
use aidash_domain::ForbiddenReason;
pub mod dreaming;
pub mod reconciliation;
pub mod synthesis;
pub mod tacit;
use crate::{Error, Result, ports::memory::*};
use aidash_domain::{memory::*, registry::EntityRef};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The units one retain request stored, and how many extracted facts the host
/// dropped because it could not admit them.
#[derive(Debug, Clone)]
pub struct Retained {
	pub units: Vec<Unit>,
	pub dropped: usize,
}

/// The candidates one Run learning step proposed, and how many extracted facts
/// the host dropped because it could not admit them.
#[derive(Debug, Clone)]
pub struct Learned {
	pub facts: Vec<Content>,
	pub candidates: Vec<Candidate>,
	pub dropped: usize,
	pub topic_slug: Option<String>,
	pub title: Option<String>,
	pub summary: Option<String>,
}

/// An authority-checked bank snapshot filtered before query execution.
pub struct SourceQueryCandidates<'query> {
	query: &'query SourceQuery,
	mode: SourceQueryMode,
	units: Vec<Unit>,
	authority_revision: String,
}

struct Budget(Allowance);
impl Budget {
	fn new(bounds: &Bounds) -> Self {
		Self(Allowance {
			calls: bounds.max_model_calls,
		})
	}
	fn allowance(&self) -> Result<Allowance> {
		if self.0.calls == 0 {
			return Err(Error::Invalid("memory model budget exhausted".into()));
		}
		Ok(self.0)
	}
	fn charge(&mut self) -> Result<()> {
		self.0.calls = self
			.0
			.calls
			.checked_sub(1)
			.ok_or_else(|| Error::Invalid("memory model call budget exceeded".into()))?;
		Ok(())
	}
}

/// Log what the host dropped or repaired in one extraction answer. Reasons and
/// counts never quote the answer, which is Tenant memory.
pub fn log_admission(
	mode: std::fmt::Arguments<'_>,
	dropped: &[extraction::Dropped],
	canonicalization: &EntityCanonicalizationCounts,
) {
	for dropped in dropped {
		tracing::warn!(
			mode,
			fact = dropped.index,
			reason = %dropped.reason,
			"memory extraction dropped a fact it could not admit"
		);
	}
	let EntityCanonicalizationCounts {
		dropped_empty_entities,
		dropped_empty_aliases,
		deduped_aliases,
		truncated_entities,
		truncated_aliases,
	} = *canonicalization;
	if canonicalization.has_truncation() {
		tracing::info!(
			mode,
			dropped_empty_entities,
			dropped_empty_aliases,
			deduped_aliases,
			truncated_entities,
			truncated_aliases,
			"memory extraction truncated entities to their bound"
		);
	} else if !canonicalization.is_empty() {
		tracing::debug!(
			mode,
			dropped_empty_entities,
			dropped_empty_aliases,
			deduped_aliases,
			"memory extraction repaired entities"
		);
	}
}

/// Model-facing data for Built-in Memory at Task start.
pub fn start_recall_content(units: &[Unit]) -> serde_json::Value {
	if units.is_empty() {
		return serde_json::json!({"status": "empty"});
	}
	let facts: Vec<_> = units
		.iter()
		.map(|unit| {
			let mut fact = serde_json::json!({
				"id": unit.id,
				"revision": unit.revision,
				"text": unit.content.text,
				"evidence": unit.content.evidence,
			});
			if !unit.deletion_marks.is_empty() {
				fact["deletion_marks"] = serde_json::json!(unit.deletion_marks);
			}
			fact
		})
		.collect();
	serde_json::json!({"status": "ready", "facts": facts})
}

/// Canonicalize a hydrated `MemoryRecall` payload so unchanged authorized
/// memories render identical bytes across steps regardless of object key
/// order, `facts` ordering, or `expired_sources` ordering (#2024).
pub fn canonical_start_recall(content: serde_json::Value) -> serde_json::Value {
	fn sort_keys(value: serde_json::Value) -> serde_json::Value {
		match value {
			serde_json::Value::Object(map) => {
				let sorted: BTreeMap<String, serde_json::Value> =
					map.into_iter().map(|(k, v)| (k, sort_keys(v))).collect();
				let mut out = serde_json::Map::with_capacity(sorted.len());
				for (k, v) in sorted {
					out.insert(k, v);
				}
				serde_json::Value::Object(out)
			}
			serde_json::Value::Array(items) => {
				serde_json::Value::Array(items.into_iter().map(sort_keys).collect())
			}
			other => other,
		}
	}
	let mut canonical = sort_keys(content);
	if let Some(map) = canonical.as_object_mut() {
		if let Some(serde_json::Value::Array(facts)) = map.get_mut("facts") {
			facts.sort_by_key(|fact| {
				let id = fact
					.get("id")
					.and_then(serde_json::Value::as_str)
					.unwrap_or_default()
					.to_owned();
				let revision = fact
					.get("revision")
					.and_then(serde_json::Value::as_i64)
					.unwrap_or_default();
				let encoded = serde_json::to_string(fact).unwrap_or_default();
				(id, revision, encoded)
			});
		}
		if let Some(serde_json::Value::Array(expired)) = map.get_mut("expired_sources") {
			expired.sort_by_key(|item| serde_json::to_string(item).unwrap_or_default());
		}
	}
	canonical
}

#[derive(Clone, Copy)]
enum RecallMode<'a> {
	Active,
	IncludingDormant,
	TaskStart { keywords: &'a [&'a str] },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceQueryMode {
	Lookup,
	Semantic,
}

pub struct Engine<'a> {
	pub provider: &'a EntityRef,
	pub policy: &'a Policy,
	pub models: &'a dyn MemoryModels,
}
pub struct Consolidated {
	pub units: Vec<Unit>,
	allowance: Allowance,
}
impl Engine<'_> {
	fn validate(&self) -> Result<()> {
		self.policy.validate().map_err(Into::into)
	}
	fn query(&self, query: &RecallQuery) -> Result<()> {
		if query.text.trim().is_empty()
			|| query.text.len() > self.policy.bounds.max_input_bytes
			|| query.max_tokens > self.policy.bounds.max_context_tokens
			|| query
				.time
				.as_ref()
				.is_some_and(|time| time.start > time.end)
		{
			return Err(Error::Invalid("invalid bounded memory query".into()));
		}
		Ok(())
	}
	pub async fn mutate(
		&self,
		scope: &mut dyn MemoryScope,
		mutation: &Mutation,
	) -> Result<Vec<Unit>> {
		self.validate()?;
		mutation.validate(self.policy)?;
		if &mutation.provider != self.provider {
			return Err(Error::Conflict("memory provider binding changed".into()));
		}
		scope
			.authorize(&mutation.bank, self.provider, "memory.write")
			.await?;
		scope.mutate(mutation, &self.policy.bounds).await
	}

	/// Ask the model for facts and keep those the host can admit. A fact that
	/// cannot be admitted is dropped and logged on its own (#1163).
	async fn extract(
		&self,
		outside: &mut crate::OutsideTx,
		text: &str,
		evidence: &[Evidence],
		mode: extraction::Mode,
		hints: &[aidash_domain::memory::dreaming::TopicHint],
		budget: &mut Budget,
	) -> Result<extraction::Admitted> {
		if text.trim().is_empty()
			|| text.len() > self.policy.bounds.max_input_bytes
			|| evidence.is_empty()
			|| evidence.len() > self.policy.bounds.max_evidence
		{
			return Err(Error::Invalid("invalid memory extraction input".into()));
		}
		let output = self
			.models
			.extract_with_hints(
				outside,
				&self.models.resolve_model(&self.policy.extraction)?,
				text,
				evidence,
				mode,
				&self.policy.bounds,
				hints,
				budget.allowance()?,
			)
			.await?;
		budget.charge()?;
		let admitted = output.output.admit(evidence, &self.policy.bounds)?;
		log_admission(
			format_args!("{mode:?}"),
			admitted.dropped(),
			&admitted.canonicalization,
		);
		Ok(admitted)
	}

	/// Caller explicitly requested admission. Run learning uses `learn` and remains a candidate.
	pub async fn retain(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		operation_id: Uuid,
		text: &str,
		evidence: &[Evidence],
	) -> Result<Retained> {
		self.validate()?;
		let provider = self.provider.clone();
		let bank_owned = bank.clone();
		let evidence_owned = evidence.to_vec();
		phases
			.read(outside, move |scope| {
				let provider = provider.clone();
				let bank = bank_owned.clone();
				let evidence = evidence_owned.clone();
				Box::pin(async move {
					scope.authorize(&bank, &provider, "memory.write").await?;
					scope.current(&bank, &evidence).await
				})
			})
			.await?;
		let extracted = self
			.extract(
				outside,
				text,
				evidence,
				extraction::Mode::Retain,
				&[],
				&mut Budget::new(&self.policy.bounds),
			)
			.await?;
		let dropped = extracted.dropped().len();
		let ids: Vec<_> = (0..extracted.facts.len())
			.map(|index| operation_unit(operation_id, index))
			.collect();
		let content = extracted.resolve(&ids, &self.policy.bounds)?;
		if content.is_empty() {
			return Ok(Retained {
				units: vec![],
				dropped,
			});
		}
		let mutation = Mutation {
			operation_id,
			provider: self.provider.clone(),
			bank: bank.clone(),
			changes: content
				.into_iter()
				.enumerate()
				.map(|(index, content)| Change::Add {
					id: operation_unit(operation_id, index),
					content,
				})
				.collect(),
		};
		// Reopen with write locks and recheck all evidence after model I/O.
		let policy = self.policy.clone();
		let provider = self.provider.clone();
		let units = phases
			.write(outside, move |scope| {
				let mutation = mutation.clone();
				let policy = policy.clone();
				let provider = provider.clone();
				Box::pin(async move {
					mutation.validate(&policy)?;
					if mutation.provider != provider {
						return Err(Error::Conflict("memory provider binding changed".into()));
					}
					scope
						.authorize(&mutation.bank, &provider, "memory.write")
						.await?;
					scope.mutate(&mutation, &policy.bounds).await
				})
			})
			.await?;
		Ok(Retained { units, dropped })
	}

	pub async fn learn(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		run: &Evidence,
		text: &str,
		evidence: &[Evidence],
	) -> Result<Learned> {
		self.validate()?;
		if !self.policy.learn_from_runs {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		let builtin = self.provider.id
			== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			&& self.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
		if !(if builtin {
			matches!(run, Evidence::JournalRange { .. })
		} else {
			matches!(run, Evidence::Run { .. })
		}) || !evidence.contains(run)
		{
			return Err(Error::Invalid(
				"Run learning needs matching durable Run or Journal evidence".into(),
			));
		}
		let (mode, permission) = if builtin {
			(extraction::Mode::OffloadedRange, "memory.write")
		} else {
			(extraction::Mode::RunCandidate, "memory.candidate.propose")
		};
		self.learn_evidence(
			outside,
			phases,
			bank,
			run,
			text,
			evidence,
			mode,
			&[],
			permission,
		)
		.await
	}

	/// Learn directly from the immutable input selected by a managed Duty.
	/// A source reader supplies both the bytes and the matching authority proof.
	pub async fn learn_versioned_source(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		source: &Evidence,
		text: &str,
	) -> Result<Learned> {
		self.learn_versioned_source_with_hints(outside, phases, bank, source, text, &[])
			.await
	}

	/// Learn from a versioned source while supplying bounded existing topic
	/// `(slug, title)` hints from the target scope's `INDEX.md` (ADR 0242).
	pub async fn learn_versioned_source_with_hints(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		source: &Evidence,
		text: &str,
		hints: &[aidash_domain::memory::dreaming::TopicHint],
	) -> Result<Learned> {
		self.validate()?;
		if self.provider.id != aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			|| self.provider.version != aidash_domain::registry::bindings::memory_defaults::VERSION
			|| !source.is_versioned_learning_source()
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		self.learn_evidence(
			outside,
			phases,
			bank,
			source,
			text,
			std::slice::from_ref(source),
			extraction::Mode::VersionedSource,
			hints,
			"memory.write",
		)
		.await
	}

	#[allow(clippy::too_many_arguments)] // Input evidence and memory authority are independent.
	async fn learn_evidence(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		source: &Evidence,
		text: &str,
		evidence: &[Evidence],
		mode: extraction::Mode,
		hints: &[aidash_domain::memory::dreaming::TopicHint],
		permission: &'static str,
	) -> Result<Learned> {
		let provider = self.provider.clone();
		let bank_owned = bank.clone();
		let evidence_owned = evidence.to_vec();
		phases
			.read(outside, move |scope| {
				let provider = provider.clone();
				let bank = bank_owned.clone();
				let evidence = evidence_owned.clone();
				Box::pin(async move {
					scope.authorize(&bank, &provider, permission).await?;
					scope.current(&bank, &evidence).await
				})
			})
			.await?;
		let extracted = self
			.extract(
				outside,
				text,
				evidence,
				mode,
				hints,
				&mut Budget::new(&self.policy.bounds),
			)
			.await?;
		if !extracted.causal.is_empty() {
			return Err(Error::Invalid(
				"automatic extraction cannot bind causal links to unadmitted batch identities"
					.into(),
			));
		}
		let dropped = extracted.dropped().len();
		let bank_owned = bank.clone();
		let source_owned = source.clone();
		let facts = extracted.facts;
		let proposed = facts.clone();
		let bounds = self.policy.bounds.clone();
		let candidates = phases
			.write(outside, move |scope| {
				let bank = bank_owned.clone();
				let source = source_owned.clone();
				let facts = proposed.clone();
				let bounds = bounds.clone();
				Box::pin(async move { scope.propose(&bank, &source, &facts, &bounds).await })
			})
			.await?;
		Ok(Learned {
			facts,
			candidates,
			dropped,
			topic_slug: extracted.topic_slug,
			title: extracted.title,
			summary: extracted.summary,
		})
	}

	/// Reconcile semantic neighbors against complete mandatory support. Model
	/// selection cannot remove a conflict or introduce a foreign revision.
	pub async fn consolidate(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		trigger: &Unit,
		snapshot: &[Unit],
	) -> Result<Consolidated> {
		self.validate()?;
		let initial = consolidation::sources(trigger, snapshot, &self.policy.bounds)?;
		let mandatory =
			consolidation::preserve_observations(&initial, snapshot, &self.policy.bounds)?;
		let known: BTreeMap<_, _> = snapshot
			.iter()
			.filter(|unit| {
				unit.visible()
					&& !unit.content.kind.derived()
					&& unit.content.kind == trigger.content.kind
					&& unit.content.learning == trigger.content.learning
					&& !mandatory.iter().any(|base| base.id == unit.id)
			})
			.map(|unit| (unit.id, unit.clone()))
			.collect();
		let mut budget = Budget::new(&self.policy.bounds);
		if known.is_empty() {
			let provider = self.provider.clone();
			let bank = trigger.bank.clone();
			let mandatory_owned = mandatory.clone();
			phases
				.write(outside, move |scope| {
					let provider = provider.clone();
					let bank = bank.clone();
					let mandatory = mandatory_owned.clone();
					Box::pin(async move {
						scope.authorize(&bank, &provider, "memory.derive").await?;
						scope.reactivate_support(&bank, &mandatory).await
					})
				})
				.await?;
			return Ok(Consolidated {
				units: mandatory,
				allowance: budget.allowance()?,
			});
		}
		let allowed_ids: Vec<_> = known.keys().copied().collect();
		let semantic = if let Some(embedding) = &self.policy.embedding {
			let provider = self.provider.clone();
			let bank = trigger.bank.clone();
			let model = embedding.clone();
			let ids = allowed_ids.clone();
			let prepared = phases
				.read(outside, move |scope| {
					let provider = provider.clone();
					let bank = bank.clone();
					let model = model.clone();
					let ids = ids.clone();
					Box::pin(async move {
						scope.authorize(&bank, &provider, "memory.derive").await?;
						scope.prepare_semantic(&bank, &model, &ids).await
					})
				})
				.await?;
			let allowance = budget.allowance()?;
			let embedded = self
				.models
				.embed(outside, embedding, &trigger.content.text, allowance)
				.await?;
			budget.charge()?;
			let bank = trigger.bank.clone();
			let limit = self.policy.bounds.max_candidates;
			phases
				.read(outside, move |scope| {
					let bank = bank.clone();
					let prepared = prepared.clone();
					let vector = embedded.output.clone();
					Box::pin(
						async move { scope.query_semantic(&bank, &prepared, &vector, limit).await },
					)
				})
				.await?
		} else {
			let provider = self.provider.clone();
			let bank = trigger.bank.clone();
			let text = trigger.content.text.clone();
			let ids = allowed_ids.clone();
			let limit = self.policy.bounds.max_candidates;
			phases
				.read(outside, move |scope| {
					let provider = provider.clone();
					let bank = bank.clone();
					let text = text.clone();
					let ids = ids.clone();
					Box::pin(async move {
						scope.authorize(&bank, &provider, "memory.derive").await?;
						scope
							.keyword(&bank, KeywordQuery::Text(&text), &ids, limit)
							.await
					})
				})
				.await?
		};
		if semantic.len() > self.policy.bounds.max_candidates
			|| semantic.iter().any(|id| !known.contains_key(id))
		{
			return Err(Error::Invalid(
				"consolidation retrieval escaped its authorized candidates".into(),
			));
		}
		let candidates: Vec<_> = semantic
			.iter()
			.collect::<BTreeSet<_>>()
			.into_iter()
			.map(|id| known[id].clone())
			.collect();
		if candidates.is_empty() {
			let bank = trigger.bank.clone();
			let mandatory_owned = mandatory.clone();
			phases
				.write(outside, move |scope| {
					let bank = bank.clone();
					let mandatory = mandatory_owned.clone();
					Box::pin(async move { scope.reactivate_support(&bank, &mandatory).await })
				})
				.await?;
			return Ok(Consolidated {
				units: mandatory,
				allowance: budget.allowance()?,
			});
		}
		let selection = self
			.models
			.consolidate(
				outside,
				&self.models.resolve_model(&self.policy.derivation)?,
				&mandatory,
				&candidates,
				&self.policy.bounds,
				budget.allowance()?,
			)
			.await?;
		budget.charge()?;
		let selected = consolidation::select(
			&mandatory,
			&candidates,
			&selection.output,
			&self.policy.bounds,
		)?;
		let units = consolidation::preserve_observations(&selected, snapshot, &self.policy.bounds)?;
		let bank = trigger.bank.clone();
		let units_owned = units.clone();
		phases
			.write(outside, move |scope| {
				let bank = bank.clone();
				let units = units_owned.clone();
				Box::pin(async move {
					let evidence: Vec<_> = units.iter().map(Unit::evidence).collect();
					scope.current(&bank, &evidence).await?;
					scope.reactivate_support(&bank, &units).await
				})
			})
			.await?;
		Ok(Consolidated {
			units,
			allowance: budget.allowance()?,
		})
	}

	/// Maintenance admits no new Run knowledge and cannot rewrite its source units.
	pub async fn maintain(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		mutation: &Mutation,
		kind: Kind,
		sources: &[Unit],
	) -> Result<Vec<Unit>> {
		self.maintain_with_allowance(
			outside,
			phases,
			mutation,
			kind,
			sources,
			Budget::new(&self.policy.bounds).allowance()?,
		)
		.await
	}
	async fn maintain_with_allowance(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		mutation: &Mutation,
		kind: Kind,
		sources: &[Unit],
		allowance: Allowance,
	) -> Result<Vec<Unit>> {
		if mutation.changes.len() != 1 || matches!(mutation.changes[0], Change::Delete { .. }) {
			return Err(Error::Invalid("invalid derived memory maintenance".into()));
		}
		let mental_model = match &mutation.changes[0] {
			Change::Add { content, .. } | Change::Correct { content, .. } => {
				content.mental_model.as_ref()
			}
			Change::Delete { .. } => unreachable!(),
		};
		let content = self
			.derive_checked(
				outside,
				phases,
				&mutation.bank,
				kind,
				mental_model,
				sources,
				allowance,
			)
			.await?;
		let mut publication = mutation.clone();
		match &mut publication.changes[0] {
			Change::Add {
				content: target, ..
			}
			| Change::Correct {
				content: target, ..
			} => *target = content,
			Change::Delete { .. } => unreachable!("checked above"),
		}
		let policy = self.policy.clone();
		let provider = self.provider.clone();
		phases
			.write(outside, move |scope| {
				let mutation = publication.clone();
				let policy = policy.clone();
				let provider = provider.clone();
				Box::pin(async move {
					mutation.validate(&policy)?;
					if mutation.provider != provider {
						return Err(Error::Conflict("memory provider binding changed".into()));
					}
					scope
						.authorize(&mutation.bank, &provider, "memory.write")
						.await?;
					scope.mutate(&mutation, &policy.bounds).await
				})
			})
			.await
	}

	/// Derive the Observation of consolidated sources. It returns outside any
	/// transaction, so the caller opens a fresh write phase to check and
	/// publish the Observation (ADR 0224, ADR 0234).
	pub async fn derive_observation(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		sources: &Consolidated,
	) -> Result<Content> {
		self.derive_checked(
			outside,
			phases,
			bank,
			Kind::Observation,
			None,
			&sources.units,
			sources.allowance,
		)
		.await
	}

	/// Check the sources, ask the derivation model outside the database and
	/// verify that the answer invents no support.
	#[allow(clippy::too_many_arguments)]
	async fn derive_checked(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		kind: Kind,
		mental_model: Option<&MentalModel>,
		sources: &[Unit],
		allowance: Allowance,
	) -> Result<Content> {
		self.validate()?;
		if !kind.derived()
			|| sources.is_empty()
			|| sources.len() > self.policy.bounds.max_candidates
			|| sources
				.iter()
				.any(|unit| !unit.visible() || unit.bank != *bank)
		{
			return Err(Error::Invalid("invalid derived memory maintenance".into()));
		}
		if (kind == Kind::MentalModel) != mental_model.is_some() {
			return Err(Error::Invalid(
				"mental model maintenance requires its recurring question".into(),
			));
		}
		let evidence: Vec<_> = sources.iter().map(Unit::evidence).collect();
		let provider = self.provider.clone();
		let bank_owned = bank.clone();
		let evidence_owned = evidence.clone();
		phases
			.read(outside, move |scope| {
				let provider = provider.clone();
				let bank = bank_owned.clone();
				let evidence = evidence_owned.clone();
				Box::pin(async move {
					scope.authorize(&bank, &provider, "memory.derive").await?;
					scope.current(&bank, &evidence).await
				})
			})
			.await?;
		let mut budget = Budget(allowance);
		let result = self
			.models
			.derive(
				outside,
				&self.models.resolve_model(&self.policy.derivation)?,
				kind,
				mental_model,
				sources,
				&self.policy.bounds,
				budget.allowance()?,
			)
			.await?;
		budget.charge()?;
		let mut content = result.output;
		content.validate(&self.policy.bounds)?;
		if content.kind != kind
			|| content.mental_model.as_ref() != mental_model
			|| content.verification != Verification::Unverified
			|| content.evidence.is_empty()
			|| content.evidence.iter().any(|e| !evidence.contains(e))
			|| (kind == Kind::Observation
				&& content.evidence.iter().collect::<BTreeSet<_>>()
					!= evidence.iter().collect::<BTreeSet<_>>())
		{
			return Err(Error::Invalid("derived memory invented support".into()));
		}
		if self.provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			&& self.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION
		{
			content.verification = Verification::Recorded;
		}
		Ok(content)
	}

	pub async fn recall(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		query: &RecallQuery,
	) -> Result<Recall> {
		self.recall_in(
			outside,
			phases,
			bank,
			query,
			&mut Budget::new(&self.policy.bounds),
			RecallMode::Active,
		)
		.await
	}
	/// Return authorized Task-start candidates that fit individually. The caller
	/// ranks and packs the combined results from all eligible banks.
	pub async fn recall_at_task_start(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		query: &RecallQuery,
		keywords: &[&str],
	) -> Result<Recall> {
		self.recall_in(
			outside,
			phases,
			bank,
			query,
			&mut Budget::new(&self.policy.bounds),
			RecallMode::TaskStart { keywords },
		)
		.await
	}

	/// The Thread index arm is optional: an embedding outage, missing balance
	/// or a not yet embedded Unit leaves keyword, time and link search (#1123).
	#[allow(clippy::too_many_arguments)]
	async fn thread_semantic(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		text: &str,
		allowed: &BTreeSet<Uuid>,
		prepared: Option<PreparedSemantic>,
		limit: usize,
		budget: &mut Budget,
	) -> Result<Vec<Uuid>> {
		let Some(prepared) = prepared else {
			self.models.record_thread_index_fallback();
			return Ok(Vec::new());
		};
		let Some(config) = prepared.thread_index_embedding.clone() else {
			self.models.record_thread_index_fallback();
			return Ok(Vec::new());
		};
		let allowance = match budget.allowance() {
			Ok(allowance) => allowance,
			Err(error) => {
				tracing::warn!(thread = %bank.thread, %error, "memory search by meaning skipped");
				self.models.record_thread_index_fallback();
				return Ok(Vec::new());
			}
		};
		let embedded = match self
			.models
			.embed_thread_index(outside, &config, text, allowance)
			.await
		{
			Ok(embedded) => embedded,
			Err(
				error @ (Error::SemanticUnavailable
				| Error::RemoteSemantic(_)
				| Error::Upstream(_)
				| Error::Internal(_)
				| Error::Unavailable(_)
				| Error::BudgetExhausted { .. }),
			) => {
				tracing::warn!(thread = %bank.thread, %error, "memory search by meaning skipped");
				self.models.record_thread_index_fallback();
				return Ok(Vec::new());
			}
			Err(error) => {
				self.models.record_thread_index_fallback();
				return Err(error);
			}
		};
		let bank_owned = bank.clone();
		let queried = phases
			.read(outside, move |scope| {
				let bank = bank_owned.clone();
				let prepared = prepared.clone();
				let vector = embedded.output.clone();
				Box::pin(
					async move { scope.query_semantic(&bank, &prepared, &vector, limit).await },
				)
			})
			.await;
		match queried {
			Ok(ids) => {
				budget.charge()?;
				if ids.len() > limit || ids.iter().any(|id| !allowed.contains(id)) {
					return Err(Error::Invalid(
						"memory search by meaning escaped its authorized candidates".into(),
					));
				}
				Ok(ids)
			}
			Err(
				error @ (Error::SemanticUnavailable
				| Error::RemoteSemantic(_)
				| Error::Upstream(_)
				| Error::Internal(_)
				| Error::Unavailable(_)
				| Error::BudgetExhausted { .. }),
			) => {
				tracing::warn!(thread = %bank.thread, %error, "memory search by meaning skipped");
				self.models.record_thread_index_fallback();
				Ok(Vec::new())
			}
			Err(error) => {
				self.models.record_thread_index_fallback();
				Err(error)
			}
		}
	}
	pub async fn recall_including_dormant(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		query: &RecallQuery,
	) -> Result<Recall> {
		let provider = self.provider.clone();
		let bank_owned = bank.clone();
		phases
			.read(outside, move |scope| {
				let provider = provider.clone();
				let bank = bank_owned.clone();
				Box::pin(async move {
					scope
						.authorize(&bank, &provider, "memory.read_dormant")
						.await
				})
			})
			.await?;
		self.recall_in(
			outside,
			phases,
			bank,
			query,
			&mut Budget::new(&self.policy.bounds),
			RecallMode::IncludingDormant,
		)
		.await
	}
	/// Only visible facts that match the source selectors are eligible for a query.
	pub async fn source_query_candidates<'query>(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		query: &'query SourceQuery,
		mode: SourceQueryMode,
	) -> Result<Option<SourceQueryCandidates<'query>>> {
		self.validate()?;
		let bounds = &self.policy.bounds;
		query.validate(bounds, mode == SourceQueryMode::Semantic)?;
		scope.authorize(bank, self.provider, "memory.read").await?;
		let snapshot = match query.id {
			Some(id) => scope.lookup_snapshot(bank, id, bounds.max_units).await?,
			None => scope.recall_snapshot(bank, bounds.max_units).await?,
		};
		if snapshot.units.len() > bounds.max_units
			|| snapshot.units.iter().any(|unit| &unit.bank != bank)
		{
			return Err(Error::Invalid("invalid memory source snapshot".into()));
		}
		let candidates: Vec<_> = snapshot
			.units
			.into_iter()
			.filter(|unit| unit.visible() && query.id.is_none_or(|id| unit.id == id))
			.collect();
		let matched_ids = scope.filter_sources(&candidates, &query.source).await?;
		let units: Vec<_> = candidates
			.into_iter()
			.filter(|unit| matched_ids.contains(&unit.id))
			.collect();
		if units.is_empty() {
			return Ok(None);
		}
		Ok(Some(SourceQueryCandidates {
			query,
			mode,
			units,
			authority_revision: snapshot.authority_revision,
		}))
	}

	/// Execute a query against the candidates admitted by the source selectors.
	/// Meaning queries require an available index and never call the keyword arm.
	pub async fn query_sources(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		candidates: SourceQueryCandidates<'_>,
	) -> Result<Recall> {
		let SourceQueryCandidates {
			query,
			mode,
			units,
			authority_revision,
		} = candidates;
		let bounds = &self.policy.bounds;
		if query.max_tokens == 0 {
			return Ok(Recall::NoSpace);
		}
		if units.iter().any(|unit| &unit.bank != bank) {
			return Err(Error::Invalid("invalid memory source snapshot".into()));
		}
		let ids: Vec<_> = units.iter().map(|unit| unit.id).collect();
		let limit = bounds.max_results;
		let ranked = match mode {
			SourceQueryMode::Lookup => {
				let provider = self.provider.clone();
				let bank_owned = bank.clone();
				let text = query.text.clone();
				let ids_owned = ids.clone();
				phases
					.read(outside, move |scope| {
						let provider = provider.clone();
						let bank = bank_owned.clone();
						let text = text.clone();
						let ids = ids_owned.clone();
						Box::pin(async move {
							scope.authorize(&bank, &provider, "memory.read").await?;
							match &text {
								Some(text) => {
									scope
										.keyword(&bank, KeywordQuery::Text(text), &ids, limit)
										.await
								}
								None => Ok(ids.iter().copied().take(limit).collect()),
							}
						})
					})
					.await?
			}
			SourceQueryMode::Semantic => {
				let text = query.text.as_deref().expect("validated semantic query");
				let allowance = Budget::new(bounds).allowance()?;
				if let Some(model) = &self.policy.embedding {
					let provider = self.provider.clone();
					let bank_owned = bank.clone();
					let model_owned = model.clone();
					let ids_owned = ids.clone();
					let prepared = phases
						.read(outside, move |scope| {
							let provider = provider.clone();
							let bank = bank_owned.clone();
							let model = model_owned.clone();
							let ids = ids_owned.clone();
							Box::pin(async move {
								scope.authorize(&bank, &provider, "memory.read").await?;
								scope.prepare_semantic(&bank, &model, &ids).await
							})
						})
						.await?;
					let embedded = self.models.embed(outside, model, text, allowance).await?;
					let bank_owned = bank.clone();
					phases
						.read(outside, move |scope| {
							let bank = bank_owned.clone();
							let prepared = prepared.clone();
							let vector = embedded.output.clone();
							Box::pin(async move {
								scope.query_semantic(&bank, &prepared, &vector, limit).await
							})
						})
						.await?
				} else if self.policy.thread_index_embedding {
					let provider = self.provider.clone();
					let bank_owned = bank.clone();
					let ids_owned = ids.clone();
					let prepared = phases
						.read(outside, move |scope| {
							let provider = provider.clone();
							let bank = bank_owned.clone();
							let ids = ids_owned.clone();
							Box::pin(async move {
								scope.authorize(&bank, &provider, "memory.read").await?;
								scope.prepare_thread_semantic(&bank, &ids).await
							})
						})
						.await?
						.ok_or(Error::SemanticUnavailable)?;
					let config = prepared
						.thread_index_embedding
						.clone()
						.ok_or(Error::SemanticUnavailable)?;
					let embedded = match self
						.models
						.embed_thread_index(outside, &config, text, allowance)
						.await
					{
						Ok(embedded) => embedded,
						Err(error) => {
							self.models.record_thread_index_fallback();
							return Err(error);
						}
					};
					let bank_owned = bank.clone();
					phases
						.read(outside, move |scope| {
							let bank = bank_owned.clone();
							let prepared = prepared.clone();
							let vector = embedded.output.clone();
							Box::pin(async move {
								scope.query_semantic(&bank, &prepared, &vector, limit).await
							})
						})
						.await
						.inspect_err(|_| self.models.record_thread_index_fallback())?
				} else {
					return Err(Error::SemanticUnavailable);
				}
			}
		};
		let mut by_id: BTreeMap<_, _> = units.into_iter().map(|unit| (unit.id, unit)).collect();
		if ranked.len() > limit || by_id.len() != ids.len() {
			return Err(Error::Invalid("invalid memory source query results".into()));
		}
		let matched = !ranked.is_empty();
		let mut selected = Vec::new();
		for id in ranked {
			selected.push(by_id.remove(&id).ok_or_else(|| {
				Error::Invalid("memory source query escaped its authorized candidates".into())
			})?);
			let envelope = serde_json::to_string(&Recall::Ready {
				units: selected.clone(),
			})?;
			if self
				.models
				.tokens(&self.policy.tokenizer, &envelope)
				.await? > query.max_tokens
			{
				selected.pop();
			}
		}
		let evidence: Vec<_> = selected.iter().map(Unit::evidence).collect();
		let bank_owned = bank.clone();
		let revision = authority_revision.clone();
		phases
			.read(outside, move |scope| {
				let bank = bank_owned.clone();
				let revision = revision.clone();
				let evidence = evidence.clone();
				Box::pin(async move { scope.deliver(&bank, &revision, &evidence).await })
			})
			.await?;
		Ok(match (matched, selected.is_empty()) {
			(false, _) => Recall::Empty,
			(true, true) => Recall::NoSpace,
			(true, false) => Recall::Ready { units: selected },
		})
	}

	async fn recall_in(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		query: &RecallQuery,
		budget: &mut Budget,
		mode: RecallMode<'_>,
	) -> Result<Recall> {
		self.validate()?;
		self.query(query)?;
		if query.max_tokens == 0 {
			let provider = self.provider.clone();
			let bank_owned = bank.clone();
			phases
				.read(outside, move |scope| {
					let provider = provider.clone();
					let bank = bank_owned.clone();
					Box::pin(async move { scope.authorize(&bank, &provider, "memory.read").await })
				})
				.await?;
			return Ok(Recall::NoSpace);
		}
		let limit = self.policy.bounds.max_units;
		let cand_limit = self.policy.bounds.max_candidates;
		let include_dormant = matches!(mode, RecallMode::IncludingDormant);
		let snapshot_limit = limit
			.checked_mul(if include_dormant { 2 } else { 1 })
			.ok_or_else(|| Error::Invalid("memory snapshot bound overflow".into()))?;
		let query_kinds = query.kinds.clone();
		let query_text = query.text.clone();
		let task_start_keywords = match mode {
			RecallMode::TaskStart { keywords } => {
				Some(keywords.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
			}
			_ => None,
		};
		let has_decay = self.policy.decay.is_some();
		let embedding_role = self.policy.embedding.clone();
		let use_thread_index = self.policy.thread_index_embedding;
		let provider = self.provider.clone();
		let bank_owned = bank.clone();

		struct RecallRead {
			authority_revision: String,
			units: Vec<Unit>,
			allowed: BTreeSet<Uuid>,
			graph_edges: Vec<graph::Edge>,
			keyword: Vec<Uuid>,
			retention: BTreeMap<Uuid, f64>,
			prepared_semantic: Option<PreparedSemantic>,
			prepared_thread: Option<PreparedSemantic>,
		}

		let read = phases
			.read(outside, move |scope| {
				let provider = provider.clone();
				let bank = bank_owned.clone();
				let query_kinds = query_kinds.clone();
				let query_text = query_text.clone();
				let task_start_keywords = task_start_keywords.clone();
				let embedding_role = embedding_role.clone();
				Box::pin(async move {
					scope.authorize(&bank, &provider, "memory.read").await?;
					let snapshot = if include_dormant {
						scope
							.recall_including_dormant_snapshot(&bank, limit)
							.await?
					} else {
						scope.recall_snapshot(&bank, limit).await?
					};
					if snapshot.units.len() > snapshot_limit {
						return Err(Error::Invalid(
							"memory snapshot exceeded source limit".into(),
						));
					}
					let units: Vec<_> = snapshot
						.units
						.iter()
						.filter(|u| {
							u.visible()
								&& (query_kinds.is_empty() || query_kinds.contains(&u.content.kind))
						})
						.cloned()
						.collect();
					let allowed: BTreeSet<_> = units.iter().map(|u| u.id).collect();
					if allowed.len() != units.len() || units.iter().any(|u| u.bank != bank) {
						return Err(Error::Invalid("invalid memory snapshot".into()));
					}
					if units.is_empty() {
						scope
							.deliver(&bank, &snapshot.authority_revision, &[])
							.await?;
						return Ok(None);
					}
					let ids: Vec<_> = allowed.iter().copied().collect();
					let prepared_semantic = if let Some(role) = &embedding_role {
						Some(scope.prepare_semantic(&bank, role, &ids).await?)
					} else {
						None
					};
					let prepared_thread = if embedding_role.is_none() && use_thread_index {
						scope.prepare_thread_semantic(&bank, &ids).await?
					} else {
						None
					};
					let keyword = match &task_start_keywords {
						Some(keywords) => {
							let refs: Vec<&str> = keywords.iter().map(String::as_str).collect();
							scope
								.keyword(&bank, KeywordQuery::Any(&refs), &ids, cand_limit)
								.await?
						}
						None => {
							scope
								.keyword(&bank, KeywordQuery::Text(&query_text), &ids, cand_limit)
								.await?
						}
					};
					let retention = if has_decay {
						scope.retention_scores(&bank, &units).await?
					} else {
						BTreeMap::new()
					};
					Ok(Some(RecallRead {
						authority_revision: snapshot.authority_revision,
						units,
						allowed,
						graph_edges: snapshot.graph,
						keyword,
						retention,
						prepared_semantic,
						prepared_thread,
					}))
				})
			})
			.await?;
		let Some(RecallRead {
			authority_revision,
			units,
			allowed,
			graph_edges,
			keyword,
			retention,
			prepared_semantic,
			prepared_thread,
		}) = read
		else {
			return Ok(Recall::Empty);
		};
		let semantic = if let (Some(embedding), Some(prepared)) =
			(&self.policy.embedding, prepared_semantic)
		{
			let embedded = self
				.models
				.embed(outside, embedding, &query.text, budget.allowance()?)
				.await?;
			budget.charge()?;
			let bank_owned = bank.clone();
			phases
				.read(outside, move |scope| {
					let bank = bank_owned.clone();
					let prepared = prepared.clone();
					let vector = embedded.output.clone();
					Box::pin(async move {
						scope
							.query_semantic(&bank, &prepared, &vector, cand_limit)
							.await
					})
				})
				.await?
		} else if self.policy.thread_index_embedding {
			Box::pin(self.thread_semantic(
				outside,
				phases,
				bank,
				&query.text,
				&allowed,
				prepared_thread,
				cand_limit,
				budget,
			))
			.await?
		} else {
			Vec::new()
		};
		if semantic.len() > cand_limit || keyword.len() > cand_limit {
			return Err(Error::Invalid(
				"memory search exceeded candidate limit".into(),
			));
		}
		let temporal = recall::temporal(&units, query.time.as_ref(), cand_limit);
		let mut graph_seeds = semantic.clone();
		if self.policy.embedding.is_none() {
			graph_seeds.extend(keyword.iter().chain(&temporal).copied());
		}
		let graph =
			recall::graph_with_edges(&units, &graph_seeds, &graph_edges, &self.policy.bounds);
		let mut fused = recall::fuse_with_prior(
			&recall::Rankings {
				semantic,
				keyword,
				graph,
				temporal,
			},
			&allowed,
			allowed.len(),
			self.policy.decay.as_ref(),
			&retention,
		)?;
		let by_id: BTreeMap<_, _> = units.into_iter().map(|unit| (unit.id, unit)).collect();
		fused.sort_by_key(|hit| !by_id[&hit.id].deletion_marks.is_empty());
		let candidates: Vec<_> = fused
			.iter()
			.take(cand_limit)
			.map(|ranked| by_id[&ranked.id].clone())
			.collect();
		if candidates.is_empty() {
			let bank_owned = bank.clone();
			let revision = authority_revision.clone();
			phases
				.read(outside, move |scope| {
					let bank = bank_owned.clone();
					let revision = revision.clone();
					Box::pin(async move { scope.deliver(&bank, &revision, &[]).await })
				})
				.await?;
			return Ok(Recall::Empty);
		}
		let uses_model = self.models.reranker_uses_model(&self.policy.reranker)?;
		let allowance = if uses_model {
			budget.allowance()?
		} else {
			Allowance { calls: 0 }
		};
		// Rerank outside both database transactions (ADR 0234).
		let ranked = self
			.models
			.rerank(
				outside,
				&self.policy.reranker,
				&query.text,
				&candidates,
				allowance,
			)
			.await?;
		if uses_model {
			budget.charge()?;
		} else if ranked.usage.tokens != 0 || ranked.usage.cost_micros != 0 {
			return Err(Error::Invalid("local reranker reported model usage".into()));
		}
		let mut scores = ranked.output;
		let ranked_ids: BTreeSet<_> = scores.iter().map(|(id, _)| *id).collect();
		if scores.len() != candidates.len()
			|| ranked_ids.len() != scores.len()
			|| ranked_ids != candidates.iter().map(|unit| unit.id).collect()
			|| scores.iter().any(|(_, score)| !score.is_finite())
		{
			return Err(Error::Invalid(
				"reranker returned an invalid candidate permutation".into(),
			));
		}
		scores.sort_by(|a, b| {
			recall::compare(
				a.0,
				a.1,
				b.0,
				b.1,
				self.policy.decay.as_ref().map(|_| &retention),
			)
		});
		let diversity_lambda = self.policy.diversity_lambda_millionths;
		let bank_owned = bank.clone();
		let candidates_owned = candidates.clone();
		let (vectors, corrections) = phases
			.read(outside, move |scope| {
				let bank = bank_owned.clone();
				let candidates = candidates_owned.clone();
				Box::pin(async move {
					let vectors = if diversity_lambda.is_some() {
						scope.vectors(&bank, &candidates).await?
					} else {
						BTreeMap::new()
					};
					let corrections = scope.corrections(&candidates).await?;
					Ok((vectors, corrections))
				})
			})
			.await?;
		let mut scores = match diversity_lambda {
			Some(lambda) if scores.len() > 1 => {
				let ranked: Vec<_> = scores
					.iter()
					.map(|(id, score)| recall::Ranked {
						id: *id,
						score: *score,
					})
					.collect();
				let diversified = recall::diversify(
					&ranked,
					&vectors,
					&recall::related(&candidates),
					self.policy.decay.as_ref().map(|_| &retention),
					lambda,
					self.policy.bounds.max_results,
				)?;
				if !diversified.skipped.is_empty() {
					tracing::debug!(
						skipped = diversified.skipped.len(),
						ids = ?diversified.skipped,
						"memory diversification skipped candidates without a current embedding"
					);
				}
				diversified
					.selected
					.into_iter()
					.map(|hit| (hit.id, hit.score))
					.collect()
			}
			_ => scores,
		};
		scores.sort_by_key(|(id, _)| {
			(
				!by_id[id].deletion_marks.is_empty(),
				!corrections.contains(id),
			)
		});
		let mut selected = Vec::new();
		if matches!(mode, RecallMode::TaskStart { .. }) {
			for (id, _) in scores {
				let unit = &by_id[&id];
				let size =
					serde_json::to_vec(&start_recall_content(std::slice::from_ref(unit)))?.len();
				if size <= query.max_tokens {
					selected.push(unit.clone());
				}
			}
		} else {
			for (id, _) in scores.into_iter().take(self.policy.bounds.max_results) {
				let mut proposed = selected.clone();
				proposed.push(by_id[&id].clone());
				let envelope = serde_json::to_string(&Recall::Ready {
					units: proposed.clone(),
				})?;
				let size = self
					.models
					.tokens(&self.policy.tokenizer, &envelope)
					.await?;
				if size <= query.max_tokens {
					selected = proposed;
				}
			}
		}
		if selected.is_empty() {
			let bank_owned = bank.clone();
			let revision = authority_revision.clone();
			phases
				.read(outside, move |scope| {
					let bank = bank_owned.clone();
					let revision = revision.clone();
					Box::pin(async move { scope.deliver(&bank, &revision, &[]).await })
				})
				.await?;
			return Ok(Recall::NoSpace);
		}
		let evidence: Vec<_> = selected.iter().map(Unit::evidence).collect();
		let bank_owned = bank.clone();
		let revision = authority_revision.clone();
		phases
			.read(outside, move |scope| {
				let bank = bank_owned.clone();
				let revision = revision.clone();
				let evidence = evidence.clone();
				Box::pin(async move { scope.deliver(&bank, &revision, &evidence).await })
			})
			.await?;
		Ok(Recall::Ready { units: selected })
	}

	/// Reflection is explicitly invoked and reads admitted, currently authorized memory only.
	pub async fn reflect(
		&self,
		outside: &mut crate::OutsideTx,
		phases: &mut impl MemoryPhases,
		bank: &Bank,
		query: &RecallQuery,
	) -> Result<Reflection> {
		self.validate()?;
		self.query(query)?;
		let provider = self.provider.clone();
		let bank_owned = bank.clone();
		phases
			.read(outside, move |scope| {
				let provider = provider.clone();
				let bank = bank_owned.clone();
				Box::pin(async move { scope.authorize(&bank, &provider, "memory.reflect").await })
			})
			.await?;
		let mut budget = Budget::new(&self.policy.bounds);
		let mut context = Vec::<Unit>::new();
		let initial = self
			.recall_in(
				outside,
				phases,
				bank,
				query,
				&mut budget,
				RecallMode::Active,
			)
			.await?;
		if let Recall::Ready { units } = initial {
			context = units;
		}
		loop {
			let evidence: Vec<_> = context.iter().map(Unit::evidence).collect();
			let bank_owned = bank.clone();
			let evidence_owned = evidence.clone();
			phases
				.read(outside, move |scope| {
					let bank = bank_owned.clone();
					let evidence = evidence_owned.clone();
					Box::pin(async move { scope.current(&bank, &evidence).await })
				})
				.await?;
			let model = self.models.resolve_model(&self.policy.reflection)?;
			let allowance = budget.allowance()?;
			let output = self
				.models
				.reflect(
					outside,
					&model,
					&query.text,
					&context,
					&self.policy.bounds,
					allowance,
				)
				.await?;
			budget.charge()?;
			match output.output {
				ReflectStep::Answer { reflection } => {
					if reflection.text.trim().is_empty()
						|| reflection.evidence.is_empty()
						|| reflection.evidence.len() > self.policy.bounds.max_evidence
						|| reflection.evidence.iter().any(|e| !evidence.contains(e))
						|| self
							.models
							.tokens(&self.policy.tokenizer, &serde_json::to_string(&reflection)?)
							.await? > query.max_tokens
					{
						return Err(Error::Invalid(
							"reflection lacks current citations or exceeds budget".into(),
						));
					}
					let provider = self.provider.clone();
					let bank_owned = bank.clone();
					let ref_evidence = reflection.evidence.clone();
					phases
						.read(outside, move |scope| {
							let provider = provider.clone();
							let bank = bank_owned.clone();
							let ref_evidence = ref_evidence.clone();
							Box::pin(async move {
								scope.authorize(&bank, &provider, "memory.reflect").await?;
								scope.current(&bank, &ref_evidence).await
							})
						})
						.await?;
					return Ok(reflection);
				}
				ReflectStep::Recall { query: followup } => {
					if followup.max_tokens > query.max_tokens {
						return Err(Error::Invalid("reflection context budget exhausted".into()));
					}
					let recall = self
						.recall_in(
							outside,
							phases,
							bank,
							&followup,
							&mut budget,
							RecallMode::Active,
						)
						.await?;
					if let Recall::Ready { units } = recall {
						context = units;
					}
				}
				ReflectStep::Read { id, revision } => {
					let bank_owned = bank.clone();
					let max_units = self.policy.bounds.max_units;
					let snapshot = phases
						.read(outside, move |scope| {
							let bank = bank_owned.clone();
							Box::pin(async move { scope.recall_snapshot(&bank, max_units).await })
						})
						.await?;
					let unit = snapshot
						.units
						.into_iter()
						.find(|u| {
							u.id == id && u.revision == revision && u.visible() && &u.bank == bank
						})
						.ok_or_else(|| Error::Conflict("reflection source changed".into()))?;
					let mut proposed = context.clone();
					proposed.retain(|u| u.id != unit.id);
					proposed.push(unit);
					if proposed.len() > self.policy.bounds.max_results
						|| self
							.models
							.tokens(
								&self.policy.tokenizer,
								&serde_json::to_string(&Recall::Ready {
									units: proposed.clone(),
								})?,
							)
							.await? > query.max_tokens
					{
						return Err(Error::Invalid("reflection context budget exhausted".into()));
					}
					let evidence: Vec<_> = proposed.iter().map(Unit::evidence).collect();
					let bank_owned = bank.clone();
					let authority_revision = snapshot.authority_revision.clone();
					phases
						.read(outside, move |scope| {
							let bank = bank_owned.clone();
							let authority_revision = authority_revision.clone();
							let evidence = evidence.clone();
							Box::pin(async move {
								scope.deliver(&bank, &authority_revision, &evidence).await
							})
						})
						.await?;
					context = proposed;
				}
			}
		}
	}
}

/// Stable unit identities across extraction retries, without UUID-v5 dependencies.
fn operation_unit(operation: Uuid, index: usize) -> Uuid {
	use sha2::{Digest, Sha256};
	let mut hash = Sha256::new();
	hash.update(b"aidash-memory-unit-v1");
	hash.update(operation.as_bytes());
	hash.update((index as u64).to_be_bytes());
	let digest = hash.finalize();
	let mut bytes = [0u8; 16];
	bytes.copy_from_slice(&digest[..16]);
	bytes[6] = (bytes[6] & 0x0f) | 0x80;
	bytes[8] = (bytes[8] & 0x3f) | 0x80;
	Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests;
