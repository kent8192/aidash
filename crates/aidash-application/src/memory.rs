//! Built-in Memory: extraction of facts for Dreaming, and the synthesis of documents.
pub mod dreaming;
pub mod reconciliation;
pub mod synthesis;
pub mod tacit;
use crate::{Error, Result, ports::memory::*};
use aidash_domain::{memory::*, registry::EntityRef};
use std::collections::BTreeMap;

/// What one learning call extracted, and how many extracted facts the host
/// dropped because it could not admit them.
#[derive(Debug, Clone)]
pub struct Learned {
	pub facts: Vec<Content>,
	pub dropped: usize,
	pub topic_slug: Option<String>,
	pub title: Option<String>,
	pub summary: Option<String>,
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

/// Extracts the facts of one versioned source for Dreaming Phase 1 (ADR 0242).
pub struct Engine<'a> {
	pub provider: &'a EntityRef,
	pub policy: &'a Policy,
	pub models: &'a dyn MemoryModels,
}
impl Engine<'_> {
	/// Learn from a versioned source while supplying bounded existing topic
	/// `(slug, title)` hints from the target scope's `INDEX.md` (ADR 0242).
	///
	/// A fact that cannot be admitted is dropped and logged on its own (#1163).
	/// Nothing is written here: the caller publishes the facts in a transaction
	/// that authorizes the source again.
	pub async fn learn(
		&self,
		outside: &mut crate::OutsideTx,
		sources: &mut dyn LearningSources,
		bank: &Bank,
		source: &Evidence,
		text: &str,
		hints: &[aidash_domain::memory::dreaming::TopicHint],
	) -> Result<Learned> {
		use aidash_domain::registry::bindings::memory_defaults;
		self.policy.validate()?;
		if self.provider.id != memory_defaults::MEMORY_ID
			|| self.provider.version != memory_defaults::VERSION
			|| !source.is_versioned_learning_source()
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let bounds = &self.policy.bounds;
		if text.trim().is_empty() || text.len() > bounds.max_input_bytes {
			return Err(Error::Invalid("invalid memory extraction input".into()));
		}
		sources
			.authorize(outside, bank, self.provider, source)
			.await?;
		let mode = extraction::Mode::VersionedSource;
		let evidence = std::slice::from_ref(source);
		let answer = self
			.models
			.extract(
				outside,
				&self.models.resolve_model(&self.policy.extraction)?,
				text,
				evidence,
				mode,
				bounds,
				hints,
				Allowance {
					calls: bounds.max_model_calls,
				},
			)
			.await?;
		let admitted = answer.output.admit(evidence, bounds)?;
		log_admission(
			format_args!("{mode:?}"),
			admitted.dropped(),
			&admitted.canonicalization,
		);
		if !admitted.causal.is_empty() {
			return Err(Error::Invalid(
				"automatic extraction cannot bind causal links to unadmitted batch identities"
					.into(),
			));
		}
		Ok(Learned {
			dropped: admitted.dropped().len(),
			facts: admitted.facts,
			topic_slug: admitted.topic_slug,
			title: admitted.title,
			summary: admitted.summary,
		})
	}
}

#[cfg(test)]
mod tests;
