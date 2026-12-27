//! Canonical built-in memory definitions. The bank holds at most 64 live units;
//! retained identities and model operations are bounded to 4096 records each.
//! History and model results expire after 30 days, backups after seven days.
//! It searches by meaning only with its Thread index's embedding (#1123).
use super::*;
use crate::{context::source::*, memory::*};

pub const MEMORY_ID: &str = "aidash.memory";
pub const RERANKER_ID: &str = "aidash.memory-rrf";
pub const TOKENIZER_ID: &str = "aidash.memory-utf8";
pub const VERSION: &str = "1.0.0";

/// Internal algorithms are immutable parts of the built-in memory implementation.
pub fn is_internal_role(entry: &Entry) -> bool {
	matches!(entry.id.as_str(), RERANKER_ID | TOKENIZER_ID)
		&& definitions().is_ok_and(|entries| entries.contains(entry))
}

/// The complete built-in Memory of this release, then of the earlier ones. Runs
/// pin the exact bytes they were admitted with: the retired Query Policy until
/// #2135, and before that also the per-call caps.
fn canonical_forms() -> Result<Vec<Entry>> {
	let Some(served) = definition(MEMORY_ID, VERSION)? else {
		return Ok(vec![]);
	};
	let mut retired_query = served.clone();
	retired_query.config["context_source"]["query"] = serde_json::json!("task-inputs@1");
	let mut per_call_caps = retired_query.clone();
	let bounds = &mut per_call_caps.config["policy"]["bounds"];
	bounds["max_model_tokens"] = serde_json::json!(65_536);
	bounds["max_cost_micros"] = serde_json::json!(1_000_000);
	Ok(vec![served, retired_query, per_call_caps])
}

/// Recognize the complete canonical provider, not just its reserved name. Only a
/// complete historical definition gets the built-in closure.
pub fn is_builtin_memory(entry: &Entry) -> bool {
	entry.id == MEMORY_ID && canonical_forms().is_ok_and(|forms| forms.contains(entry))
}

/// [`is_builtin_memory`] for a saved descriptor, which keeps only the digests.
pub fn describes_builtin_memory(provider: &crate::semantic::remote::Provider) -> bool {
	use crate::registry::rules::digest;
	provider.entry.id == MEMORY_ID
		&& provider.entry.version == VERSION
		&& canonical_forms().is_ok_and(|forms| {
			forms.iter().any(|form| {
				digest(&serde_json::json!(form)) == provider.digest
					&& digest(&form.config) == provider.configuration_digest
			})
		})
}

/// What a Run compares with the digest it pinned. The Node serves the built-in
/// Memory of the running release under the version earlier releases used, so an
/// earlier Run compares its own canonical bytes instead (ADR 0202). Likewise,
/// when migration 0138 strips retired deferred budget keys and
/// `aidash.capability_unload` from an existing Agent row, active/waiting Runs
/// pinning the pre-0138 bytes keep matching iff `current` equals the exact
/// 0138 rewrite of `saved` (ADR 0272). Any other saved definition, an altered
/// built-in or Agent included, is held to `current`.
pub fn as_pinned(current: Entry, saved: &Entry) -> Entry {
	if current != *saved
		&& ((is_builtin_memory(&current) && is_builtin_memory(saved))
			|| super::is_migrated_0138_agent(&current, saved))
	{
		saved.clone()
	} else {
		current
	}
}

pub fn reference(node: &str) -> QualifiedRef {
	QualifiedRef {
		registry_deployment: node.into(),
		id: MEMORY_ID.into(),
		version: VERSION.into(),
	}
}

pub fn binding(node: &str) -> NormalizedBinding {
	NormalizedBinding {
		binding: super::Binding {
			kind: BindingKind::Memory,
			target: reference(node),
			alias: None,
			narrow: Narrowing::default(),
			members: vec![],
			exposure: None,
		},
		origin: BindingOrigin::Default,
	}
}

fn entry(id: &str, kind: &str, config: Value) -> Entry {
	Entry {
		binding_normalization: None,
		installation: None,
		id: id.into(),
		version: VERSION.into(),
		kind: kind.into(),
		name: [("en".into(), id.into())].into(),
		description: [("en".into(), "Built-in memory definition".into())].into(),
		capabilities: vec![],
		tags: vec!["system".into()],
		languages: vec![],
		schema: serde_json::json!({}),
		config,
	}
}

pub fn definitions() -> Result<Vec<Entry>> {
	let rate = Rate {
		input_per_million: 1_000_000,
		output_per_million: 1_000_000,
	};
	let policy = Policy {
		extraction: RoleModel::AgentModel,
		derivation: RoleModel::AgentModel,
		reflection: RoleModel::AgentModel,
		embedding: None,
		reranker: EntityRef {
			id: RERANKER_ID.into(),
			version: VERSION.into(),
		},
		tokenizer: EntityRef {
			id: TOKENIZER_ID.into(),
			version: VERSION.into(),
		},
		semantic_link_min_similarity_millionths: 700_000,
		prices: Prices {
			extraction: rate,
			derivation: rate,
			reflection: rate,
			embedding: rate,
			reranker: rate,
		},
		retention: Retention {
			unit_max_age_days: None,
			candidate_days: 30,
			history_days: 30,
			history_versions: 8,
			model_result_days: 30,
			backup_days: 7,
			purge_after_seconds: 3600,
			purge_batch: 128,
			max_unit_records: 4096,
			max_model_operations: 4096,
		},
		decay: None,
		diversity_lambda_millionths: None,
		bounds: Bounds {
			max_unit_bytes: 8192,
			max_input_bytes: 16384,
			max_units: 64,
			max_candidates: 32,
			max_entities: 16,
			max_evidence: 16,
			max_links: 16,
			max_graph_hops: 3,
			max_graph_visits: 64,
			max_results: 8,
			max_context_tokens: 8192,
			max_model_calls: 4,
			max_retries: 2,
			max_call_seconds: 180,
		},
		learn_from_runs: true,
		maintain_observations: true,
		refresh_mental_models: false,
		thread_index_embedding: true,
	};
	policy.validate()?;
	let provider = ProviderConfig {
		engine: EngineKind::HindsightRust,
		policy,
		context_source: Some(SourceDeclaration {
			provider: "aidash.native-context/1".into(),
			operation: "semantic_memory".into(),
			tools: SourceTools::default(),
			pin: PinPolicy::OnDemand,
			volatility: Volatility::Run,
			query: QueryPolicy::latest().into(),
			refresh: RefreshPolicy::RevisionBoundV1,
			disclosure: SourceDisclosure::default(),
			required_home: false,
		}),
	};
	Ok(vec![
		entry(
			RERANKER_ID,
			"reranker",
			serde_json::to_value(RerankerConfig::Rrf)?,
		),
		entry(
			TOKENIZER_ID,
			"tokenizer",
			serde_json::to_value(TokenizerConfig::Utf8UpperBound)?,
		),
		entry(MEMORY_ID, "memory", serde_json::to_value(provider)?),
	])
}

/// Resolve an immutable internal role without consulting the Tenant Registry.
pub fn definition(id: &str, version: &str) -> Result<Option<Entry>> {
	if version != VERSION || !matches!(id, MEMORY_ID | RERANKER_ID | TOKENIZER_ID) {
		return Ok(None);
	}
	Ok(definitions()?.into_iter().find(|entry| entry.id == id))
}
