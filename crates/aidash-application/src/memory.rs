//! Native retain/recall/derived-memory/reflect orchestration adapted from Hindsight.
pub mod dreaming;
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
		text: &str,
		evidence: &[Evidence],
		mode: extraction::Mode,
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
			.extract(
				&self.models.resolve_model(&self.policy.extraction)?,
				text,
				evidence,
				mode,
				&self.policy.bounds,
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
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		operation_id: Uuid,
		text: &str,
		evidence: &[Evidence],
	) -> Result<Retained> {
		self.validate()?;
		scope.authorize(bank, self.provider, "memory.write").await?;
		scope.current(bank, evidence).await?;
		scope.leave().await?;
		let extracted = self
			.extract(
				text,
				evidence,
				extraction::Mode::Retain,
				&mut Budget::new(&self.policy.bounds),
			)
			.await?;
		scope.reenter().await?;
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
		// The adapter locks and rechecks all evidence after model I/O.
		Ok(Retained {
			units: self.mutate(scope, &mutation).await?,
			dropped,
		})
	}

	pub async fn learn(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		run: &Evidence,
		text: &str,
		evidence: &[Evidence],
	) -> Result<Learned> {
		self.validate()?;
		if !self.policy.learn_from_runs {
			return Err(Error::Forbidden);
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
		self.learn_evidence(scope, bank, run, text, evidence, mode, permission)
			.await
	}

	/// Learn directly from the immutable input selected by a managed Duty.
	/// A source reader supplies both the bytes and the matching authority proof.
	pub async fn learn_versioned_source(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		source: &Evidence,
		text: &str,
	) -> Result<Learned> {
		self.validate()?;
		if self.provider.id != aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			|| self.provider.version != aidash_domain::registry::bindings::memory_defaults::VERSION
			|| !source.is_versioned_learning_source()
		{
			return Err(Error::Forbidden);
		}
		self.learn_evidence(
			scope,
			bank,
			source,
			text,
			std::slice::from_ref(source),
			extraction::Mode::VersionedSource,
			"memory.write",
		)
		.await
	}

	#[allow(clippy::too_many_arguments)] // Input evidence and memory authority are independent.
	async fn learn_evidence(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		source: &Evidence,
		text: &str,
		evidence: &[Evidence],
		mode: extraction::Mode,
		permission: &str,
	) -> Result<Learned> {
		scope.authorize(bank, self.provider, permission).await?;
		scope.current(bank, evidence).await?;
		scope.leave().await?;
		let extracted = self
			.extract(text, evidence, mode, &mut Budget::new(&self.policy.bounds))
			.await?;
		scope.reenter().await?;
		// Proposal rechecks every source against the rows as they are now.
		if !extracted.causal.is_empty() {
			return Err(Error::Invalid(
				"automatic extraction cannot bind causal links to unadmitted batch identities"
					.into(),
			));
		}
		let dropped = extracted.dropped().len();
		Ok(Learned {
			candidates: scope
				.propose(bank, source, &extracted.facts, &self.policy.bounds)
				.await?,
			facts: extracted.facts,
			dropped,
		})
	}

	/// Reconcile semantic neighbors against complete mandatory support. Model
	/// selection cannot remove a conflict or introduce a foreign revision.
	pub async fn consolidate(
		&self,
		scope: &mut dyn MemoryScope,
		trigger: &Unit,
		snapshot: &[Unit],
	) -> Result<Consolidated> {
		self.validate()?;
		scope
			.authorize(&trigger.bank, self.provider, "memory.derive")
			.await?;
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
			.map(|unit| (unit.id, unit))
			.collect();
		let mut budget = Budget::new(&self.policy.bounds);
		if known.is_empty() {
			scope.reactivate_support(&trigger.bank, &mandatory).await?;
			return Ok(Consolidated {
				units: mandatory,
				allowance: budget.allowance()?,
			});
		}
		let semantic = if let Some(embedding) = &self.policy.embedding {
			let output = scope
				.semantic(
					&trigger.bank,
					embedding,
					&trigger.content.text,
					&known.keys().copied().collect::<Vec<_>>(),
					self.policy.bounds.max_candidates,
					budget.allowance()?,
				)
				.await?;
			budget.charge()?;
			output.output
		} else {
			scope
				.keyword(
					&trigger.bank,
					KeywordQuery::Text(&trigger.content.text),
					&known.keys().copied().collect::<Vec<_>>(),
					self.policy.bounds.max_candidates,
				)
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
			scope.reactivate_support(&trigger.bank, &mandatory).await?;
			return Ok(Consolidated {
				units: mandatory,
				allowance: budget.allowance()?,
			});
		}
		scope.leave().await?;
		let selection = self
			.models
			.consolidate(
				&self.models.resolve_model(&self.policy.derivation)?,
				&mandatory,
				&candidates,
				&self.policy.bounds,
				budget.allowance()?,
			)
			.await?;
		scope.reenter().await?;
		budget.charge()?;
		let selected = consolidation::select(
			&mandatory,
			&candidates,
			&selection.output,
			&self.policy.bounds,
		)?;
		let units = consolidation::preserve_observations(&selected, snapshot, &self.policy.bounds)?;
		scope
			.current(
				&trigger.bank,
				&units.iter().map(Unit::evidence).collect::<Vec<_>>(),
			)
			.await?;
		scope.reactivate_support(&trigger.bank, &units).await?;
		Ok(Consolidated {
			units,
			allowance: budget.allowance()?,
		})
	}

	/// Maintenance admits no new Run knowledge and cannot rewrite its source units.
	pub async fn maintain(
		&self,
		scope: &mut dyn MemoryScope,
		mutation: &Mutation,
		kind: Kind,
		sources: &[Unit],
	) -> Result<Vec<Unit>> {
		self.maintain_with_allowance(
			scope,
			mutation,
			kind,
			sources,
			Budget::new(&self.policy.bounds).allowance()?,
		)
		.await
	}
	async fn maintain_with_allowance(
		&self,
		scope: &mut dyn MemoryScope,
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
				scope,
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
		self.mutate(scope, &publication).await
	}

	/// Derive the Observation of consolidated sources. It returns with the
	/// scope back in the database, so the caller decides whether to add,
	/// correct or skip the Observation against the rows as they are after the
	/// model call (ADR 0224), then publishes it with [`Self::mutate`].
	pub async fn derive_observation(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		sources: &Consolidated,
	) -> Result<Content> {
		self.derive_checked(
			scope,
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
	async fn derive_checked(
		&self,
		scope: &mut dyn MemoryScope,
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
		scope
			.authorize(bank, self.provider, "memory.derive")
			.await?;
		scope.current(bank, &evidence).await?;
		let mut budget = Budget(allowance);
		scope.leave().await?;
		let result = self
			.models
			.derive(
				&self.models.resolve_model(&self.policy.derivation)?,
				kind,
				mental_model,
				sources,
				&self.policy.bounds,
				budget.allowance()?,
			)
			.await?;
		scope.reenter().await?;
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
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		query: &RecallQuery,
	) -> Result<Recall> {
		self.recall_in(
			scope,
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
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		query: &RecallQuery,
		keywords: &[&str],
	) -> Result<Recall> {
		self.recall_in(
			scope,
			bank,
			query,
			&mut Budget::new(&self.policy.bounds),
			RecallMode::TaskStart { keywords },
		)
		.await
	}

	/// The Thread index arm is optional: an embedding outage, missing balance
	/// or a not yet embedded Unit leaves keyword, time and link search (#1123).
	async fn thread_semantic(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		text: &str,
		allowed: &BTreeSet<Uuid>,
		limit: usize,
		budget: &mut Budget,
	) -> Result<Vec<Uuid>> {
		let ids: Vec<_> = allowed.iter().copied().collect();
		let allowance = match budget.allowance() {
			Ok(allowance) => allowance,
			Err(error) => {
				tracing::warn!(thread = %bank.thread, %error, "memory search by meaning skipped");
				return Ok(Vec::new());
			}
		};
		match scope
			.thread_semantic(bank, text, &ids, limit, allowance)
			.await
		{
			Ok(Some(output)) => {
				budget.charge()?;
				if output.output.len() > limit
					|| output.output.iter().any(|id| !allowed.contains(id))
				{
					return Err(Error::Invalid(
						"memory search by meaning escaped its authorized candidates".into(),
					));
				}
				Ok(output.output)
			}
			Ok(None) => Ok(Vec::new()),
			Err(
				error @ (Error::SemanticUnavailable
				| Error::RemoteSemantic(_)
				| Error::Upstream(_)
				| Error::Internal(_)
				| Error::Unavailable(_)
				| Error::BudgetExhausted { .. }),
			) => {
				tracing::warn!(thread = %bank.thread, %error, "memory search by meaning skipped");
				Ok(Vec::new())
			}
			Err(error) => Err(error),
		}
	}
	pub async fn recall_including_dormant(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		query: &RecallQuery,
	) -> Result<Recall> {
		scope
			.authorize(bank, self.provider, "memory.read_dormant")
			.await?;
		self.recall_in(
			scope,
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
		scope: &mut dyn MemoryScope,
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
		scope.authorize(bank, self.provider, "memory.read").await?;
		if query.max_tokens == 0 {
			return Ok(Recall::NoSpace);
		}
		if units.iter().any(|unit| &unit.bank != bank) {
			return Err(Error::Invalid("invalid memory source snapshot".into()));
		}
		let ids: Vec<_> = units.iter().map(|unit| unit.id).collect();
		let limit = bounds.max_results;
		let ranked = match mode {
			SourceQueryMode::Lookup => match &query.text {
				Some(text) => {
					scope
						.keyword(bank, KeywordQuery::Text(text), &ids, limit)
						.await?
				}
				None => ids.iter().copied().take(limit).collect(),
			},
			SourceQueryMode::Semantic => {
				let text = query.text.as_deref().expect("validated semantic query");
				let allowance = Budget::new(bounds).allowance()?;
				if let Some(model) = &self.policy.embedding {
					scope
						.semantic(bank, model, text, &ids, limit, allowance)
						.await?
						.output
				} else if self.policy.thread_index_embedding {
					scope
						.thread_semantic(bank, text, &ids, limit, allowance)
						.await?
						.ok_or(Error::SemanticUnavailable)?
						.output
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
		scope.deliver(bank, &authority_revision, &evidence).await?;
		Ok(match (matched, selected.is_empty()) {
			(false, _) => Recall::Empty,
			(true, true) => Recall::NoSpace,
			(true, false) => Recall::Ready { units: selected },
		})
	}

	async fn recall_in(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		query: &RecallQuery,
		budget: &mut Budget,
		mode: RecallMode<'_>,
	) -> Result<Recall> {
		self.validate()?;
		self.query(query)?;
		scope.authorize(bank, self.provider, "memory.read").await?;
		if query.max_tokens == 0 {
			return Ok(Recall::NoSpace);
		}
		let limit = self.policy.bounds.max_units;
		let include_dormant = matches!(mode, RecallMode::IncludingDormant);
		let snapshot = if include_dormant {
			scope.recall_including_dormant_snapshot(bank, limit).await?
		} else {
			scope.recall_snapshot(bank, limit).await?
		};
		let snapshot_limit = limit
			.checked_mul(if include_dormant { 2 } else { 1 })
			.ok_or_else(|| Error::Invalid("memory snapshot bound overflow".into()))?;
		if snapshot.units.len() > snapshot_limit {
			return Err(Error::Invalid(
				"memory snapshot exceeded source limit".into(),
			));
		}
		let units: Vec<_> = snapshot
			.units
			.iter()
			.filter(|u| {
				u.visible() && (query.kinds.is_empty() || query.kinds.contains(&u.content.kind))
			})
			.cloned()
			.collect();
		let allowed: BTreeSet<_> = units.iter().map(|u| u.id).collect();
		if allowed.len() != units.len() || units.iter().any(|u| &u.bank != bank) {
			return Err(Error::Invalid("invalid memory snapshot".into()));
		}
		if units.is_empty() {
			scope
				.deliver(bank, &snapshot.authority_revision, &[])
				.await?;
			return Ok(Recall::Empty);
		}
		let ids: Vec<_> = allowed.iter().copied().collect();
		let limit = self.policy.bounds.max_candidates;
		let semantic = if let Some(embedding) = &self.policy.embedding {
			let output = scope
				.semantic(
					bank,
					embedding,
					&query.text,
					&ids,
					limit,
					budget.allowance()?,
				)
				.await?;
			budget.charge()?;
			output.output
		} else if self.policy.thread_index_embedding {
			// Boxed: recall runs deep inside worker turns, and this optional
			// arm's state would otherwise widen every recall future's stack frame.
			Box::pin(self.thread_semantic(scope, bank, &query.text, &allowed, limit, budget))
				.await?
		} else {
			Vec::new()
		};
		let keyword_query = match mode {
			RecallMode::TaskStart { keywords } => KeywordQuery::Any(keywords),
			_ => KeywordQuery::Text(&query.text),
		};
		let keyword = scope.keyword(bank, keyword_query, &ids, limit).await?;
		if semantic.len() > limit || keyword.len() > limit {
			return Err(Error::Invalid(
				"memory search exceeded candidate limit".into(),
			));
		}
		let temporal = recall::temporal(&units, query.time.as_ref(), limit);
		let mut graph_seeds = semantic.clone();
		if self.policy.embedding.is_none() {
			graph_seeds.extend(keyword.iter().chain(&temporal).copied());
		}
		let graph =
			recall::graph_with_edges(&units, &graph_seeds, &snapshot.graph, &self.policy.bounds);
		let retention = if self.policy.decay.is_some() {
			scope.retention_scores(bank, &units).await?
		} else {
			BTreeMap::new()
		};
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
			.take(limit)
			.map(|ranked| by_id[&ranked.id].clone())
			.collect();
		if candidates.is_empty() {
			scope
				.deliver(bank, &snapshot.authority_revision, &[])
				.await?;
			return Ok(Recall::Empty);
		}
		let uses_model = self.models.reranker_uses_model(&self.policy.reranker)?;
		let allowance = if uses_model {
			budget.allowance()?
		} else {
			Allowance { calls: 0 }
		};
		// A model reranker is a provider call: leave the database around it
		// (ADR 0224). Delivery below rechecks what the candidates were read
		// from. A local reranker calls nothing and stays.
		if uses_model {
			scope.leave().await?;
		}
		let ranked = self
			.models
			.rerank(&self.policy.reranker, &query.text, &candidates, allowance)
			.await;
		if uses_model {
			scope.reenter().await?;
		}
		let ranked = ranked?;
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
		let mut scores = match self.policy.diversity_lambda_millionths {
			Some(lambda) if scores.len() > 1 => {
				self.diversify(
					scope,
					bank,
					&candidates,
					scores,
					self.policy.decay.as_ref().map(|_| &retention),
					lambda,
				)
				.await?
			}
			_ => scores,
		};
		let corrections = scope.corrections(&candidates).await?;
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
			scope
				.deliver(bank, &snapshot.authority_revision, &[])
				.await?;
			return Ok(Recall::NoSpace);
		}
		let evidence: Vec<_> = selected.iter().map(Unit::evidence).collect();
		scope
			.deliver(bank, &snapshot.authority_revision, &evidence)
			.await?;
		Ok(Recall::Ready { units: selected })
	}

	/// Reorder the reranked, already authorized candidates by Maximal Marginal Relevance
	/// before token packing. It only reorders or drops those candidates; a candidate
	/// without a current vector keeps competing on relevance and is reported, never dropped.
	async fn diversify(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		candidates: &[Unit],
		scores: Vec<(Uuid, f64)>,
		retention: Option<&BTreeMap<Uuid, f64>>,
		lambda_millionths: u32,
	) -> Result<Vec<(Uuid, f64)>> {
		let vectors = scope.vectors(bank, candidates).await?;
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
			&recall::related(candidates),
			retention,
			lambda_millionths,
			self.policy.bounds.max_results,
		)?;
		if !diversified.skipped.is_empty() {
			tracing::debug!(
				skipped = diversified.skipped.len(),
				ids = ?diversified.skipped,
				"memory diversification skipped candidates without a current embedding"
			);
		}
		Ok(diversified
			.selected
			.into_iter()
			.map(|hit| (hit.id, hit.score))
			.collect())
	}

	/// Reflection is explicitly invoked and reads admitted, currently authorized memory only.
	pub async fn reflect(
		&self,
		scope: &mut dyn MemoryScope,
		bank: &Bank,
		query: &RecallQuery,
	) -> Result<Reflection> {
		self.validate()?;
		self.query(query)?;
		scope
			.authorize(bank, self.provider, "memory.reflect")
			.await?;
		let mut budget = Budget::new(&self.policy.bounds);
		let mut context = Vec::<Unit>::new();
		let initial = self
			.recall_in(scope, bank, query, &mut budget, RecallMode::Active)
			.await?;
		if let Recall::Ready { units } = initial {
			context = units;
		}
		loop {
			let evidence: Vec<_> = context.iter().map(Unit::evidence).collect();
			scope.current(bank, &evidence).await?;
			let model = self.models.resolve_model(&self.policy.reflection)?;
			let allowance = budget.allowance()?;
			// The answer is checked against current memory after the call.
			scope.leave().await?;
			let output = self
				.models
				.reflect(
					&model,
					&query.text,
					&context,
					&self.policy.bounds,
					allowance,
				)
				.await;
			scope.reenter().await?;
			let output = output?;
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
					scope
						.authorize(bank, self.provider, "memory.reflect")
						.await?;
					scope.current(bank, &reflection.evidence).await?;
					return Ok(reflection);
				}
				ReflectStep::Recall { query: followup } => {
					if followup.max_tokens > query.max_tokens {
						return Err(Error::Invalid("reflection context budget exhausted".into()));
					}
					let recall = self
						.recall_in(scope, bank, &followup, &mut budget, RecallMode::Active)
						.await?;
					if let Recall::Ready { units } = recall {
						context = units;
					}
				}
				ReflectStep::Read { id, revision } => {
					let snapshot = scope
						.recall_snapshot(bank, self.policy.bounds.max_units)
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
					scope
						.deliver(bank, &snapshot.authority_revision, &evidence)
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
