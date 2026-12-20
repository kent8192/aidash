//! Native retain/recall/derived-memory/reflect orchestration adapted from Hindsight.
pub mod dreaming;
pub mod synthesis;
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

/// Model-facing data for Built-in Memory.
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
		for dropped in &admitted.dropped {
			tracing::warn!(
				?mode,
				fact = dropped.index,
				reason = %dropped.reason,
				"memory extraction dropped a fact it could not admit"
			);
		}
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
		let extracted = self
			.extract(
				text,
				evidence,
				extraction::Mode::Retain,
				&mut Budget::new(&self.policy.bounds),
			)
			.await?;
		let dropped = extracted.dropped.len();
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
		let extracted = self
			.extract(text, evidence, mode, &mut Budget::new(&self.policy.bounds))
			.await?;
		if !extracted.causal.is_empty() {
			return Err(Error::Invalid(
				"automatic extraction cannot bind causal links to unadmitted batch identities"
					.into(),
			));
		}
		Ok(Learned {
			candidates: scope
				.propose(bank, source, &extracted.facts, &self.policy.bounds)
				.await?,
			facts: extracted.facts,
			dropped: extracted.dropped.len(),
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

	pub async fn maintain_consolidated(
		&self,
		scope: &mut dyn MemoryScope,
		mutation: &Mutation,
		sources: &Consolidated,
	) -> Result<Vec<Unit>> {
		self.maintain_with_allowance(
			scope,
			mutation,
			Kind::Observation,
			&sources.units,
			sources.allowance,
		)
		.await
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
		self.validate()?;
		if !kind.derived()
			|| sources.is_empty()
			|| sources.len() > self.policy.bounds.max_candidates
			|| sources
				.iter()
				.any(|unit| !unit.visible() || unit.bank != mutation.bank)
			|| mutation.changes.len() != 1
			|| matches!(mutation.changes[0], Change::Delete { .. })
		{
			return Err(Error::Invalid("invalid derived memory maintenance".into()));
		}
		let mental_model = match &mutation.changes[0] {
			Change::Add { content, .. } | Change::Correct { content, .. } => {
				content.mental_model.as_ref()
			}
			Change::Delete { .. } => unreachable!(),
		};
		if (kind == Kind::MentalModel) != mental_model.is_some() {
			return Err(Error::Invalid(
				"mental model maintenance requires its recurring question".into(),
			));
		}
		let evidence: Vec<_> = sources.iter().map(Unit::evidence).collect();
		scope
			.authorize(&mutation.bank, self.provider, "memory.derive")
			.await?;
		scope.current(&mutation.bank, &evidence).await?;
		let mut budget = Budget(allowance);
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
