//! New registrations and the current system definitions use the latest
//! versioned policies (ADR 0249).
use super::*;
use crate::registry::apply_definition_defaults;
use aidash_domain::{
	context::source::{QueryPolicy, RefreshPolicy, SourceDeclaration},
	exposure::ExposurePolicy,
	harness_contract::{HarnessContract, HarnessContractPin},
	model::{CacheMode, ModelConfig, WireApi},
	projection::{ProjectionFamily, ProjectionPin},
	registry::{
		bindings::{AgentBindings, memory_defaults, source_defaults},
		fields::{AGENT_REGISTRATION, MODEL_REGISTRATION, OnRegister, SOURCE_REGISTRATION},
	},
};
use serde_json::Value;
use std::{collections::BTreeSet, mem::discriminant};

const AGENT: &str = "registered agent";
const MODEL: &str = "registered model";
const SOURCE: &str = "registered source";
const UNDECLARED_SOURCE: &str = "registered source without a declaration";

/// Policies that still lag while an open Issue moves them, as
/// `(subject, policy, Issues)`. An entry that no longer lags fails the test, so
/// the change that resolves the Issue deletes its entries.
const PHASED: &[(&str, &str, &[u32])] = &[
	// Registration writes a cache choice that the Harness should make.
	(AGENT, "prompt_cache", &[2133]),
	(SOURCE, "query", &[2135]),
	(UNDECLARED_SOURCE, "query", &[2135]),
	(memory_defaults::MEMORY_ID, "query", &[2135]),
	(source_defaults::WORKSPACE_OBSERVATION_ID, "query", &[2135]),
	(AGENT, "exposure", &[2136, 2137]),
	(configurator::ID, "exposure", &[2136, 2137]),
	(MODEL, "wire_api", &[2139]),
];

/// The policies of `checks` that are not current.
fn lagging<const N: usize>(checks: [(&'static str, bool); N]) -> Vec<&'static str> {
	checks
		.into_iter()
		.filter(|(_, current)| !current)
		.map(|(policy, _)| policy)
		.collect()
}

/// Judged by what the Agent means, so a definition may omit a policy as long
/// as the omitted meaning is the latest one.
fn agent_lag(config: &Value) -> Vec<&'static str> {
	let AgentBindings {
		model: _,
		reference_embedding: _,
		instructions: _,
		bindings: _,
		remove_default: _,
		exposure,
		projection_version,
		harness_contract,
		prompt_cache,
		agent_plugins: _,
		agent_plugin_settings: _,
	} = serde_json::from_value(config.clone()).unwrap();
	let exposure = exposure.unwrap_or_else(ExposurePolicy::from_omitted);
	let projection =
		projection_version.unwrap_or(ProjectionPin::Active(ProjectionFamily::from_omitted()));
	let contract =
		harness_contract.unwrap_or(HarnessContractPin::Active(HarnessContract::from_omitted()));
	lagging([
		// Budgets are tuned per Agent; only the policy version is compared.
		(
			"exposure",
			discriminant(&exposure) == discriminant(&ExposurePolicy::latest()),
		),
		(
			"projection_version",
			projection == ProjectionPin::Active(ProjectionFamily::latest()),
		),
		(
			"harness_contract",
			contract == HarnessContractPin::Active(HarnessContract::latest()),
		),
		// The Harness decides caching, so a definition names nothing (ADR 0115).
		("prompt_cache", prompt_cache.is_none()),
	])
}

/// `config` is a Model on an OpenRouter route that supports every choice.
fn model_lag(config: &Value) -> Vec<&'static str> {
	let ModelConfig {
		provider: _,
		model_id: _,
		endpoint: _,
		provider_credential: _,
		plan_connection: _,
		wire_api,
		request_timeout_secs: _,
		streaming: _,
		stream_stall_timeout_secs: _,
		reasoning_effort: _,
		reasoning_passback: _,
		context_window: _,
		compaction_threshold: _,
		provider_max_output_tokens: _,
		modalities: _,
		max_images_per_request: _,
		media_routes: _,
		provider_route: _,
		cost: _,
		cache_mode,
	} = serde_json::from_value(config.clone()).unwrap();
	lagging([
		("wire_api", wire_api == Some(WireApi::Responses)),
		("cache_mode", cache_mode == Some(CacheMode::Explicit)),
	])
}

/// Sources and Memory providers carry the same optional declaration.
fn source_lag(config: &Value) -> Vec<&'static str> {
	let declaration: Option<SourceDeclaration> =
		serde_json::from_value(config["context_source"].clone()).unwrap();
	let (query, refresh) = declaration.map_or(
		(QueryPolicy::from_omitted(), RefreshPolicy::from_omitted()),
		|SourceDeclaration {
		     provider: _,
		     operation: _,
		     tools: _,
		     pin: _,
		     volatility: _,
		     query,
		     refresh,
		     disclosure: _,
		     required_home: _,
		 }| (query, refresh),
	);
	lagging([
		("query", query == QueryPolicy::latest()),
		("refresh", refresh == RefreshPolicy::latest()),
	])
}

fn lag(entry: &Entry) -> Vec<&'static str> {
	match entry.kind.as_str() {
		"agent" => agent_lag(&entry.config),
		"model" => model_lag(&entry.config),
		"source" | "memory" => source_lag(&entry.config),
		_ => vec![],
	}
}

/// The least a person can write for each kind, on a route and an adapter that
/// support every policy, with the registration defaults applied.
async fn registered() -> [(&'static str, Entry); 4] {
	let mut scope = Writer::default();
	let mut model = crate::test_support::entry(
		"model",
		"model",
		json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"anthropic/claude-haiku-5.5","endpoint":"https://openrouter.ai/api/v1","context_window":200_000,"modalities":["text"],"cost":{}}),
	);
	apply_definition_defaults(&mut scope, &mut model).await;
	scope.insert_definition(&model).await.unwrap();
	let mut agent = crate::test_support::entry(
		"agent",
		"agent",
		json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work"}),
	);
	apply_definition_defaults(&mut scope, &mut agent).await;
	let native = json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"}});
	let mut undeclared = crate::test_support::entry("undeclared", "source", native.clone());
	apply_definition_defaults(&mut scope, &mut undeclared).await;
	let mut source = crate::test_support::entry("source", "source", native);
	source.config["context_source"] = json!({"provider":"aidash.native-context/1","operation":"workspace_retrieval","tools":{"read":[],"write":[],"detail":null}});
	apply_definition_defaults(&mut scope, &mut source).await;
	[
		(MODEL, model),
		(AGENT, agent),
		(UNDECLARED_SOURCE, undeclared),
		(SOURCE, source),
	]
}

/// The newest version of every definition this release declares or seeds.
/// Older versions stay pinned with their published bytes.
async fn current_system_definitions() -> BTreeMap<String, Entry> {
	let validation = DefinitionValidation::new(Arc::new(Contracts));
	let mut seeded = Writer::default();
	seed(&mut seeded, &validation, NODE).await.unwrap();
	let version = |entry: &Entry| semver::Version::parse(&entry.version).unwrap();
	let mut current: BTreeMap<String, Entry> = BTreeMap::new();
	for entry in declarations(&validation, NODE)
		.unwrap()
		.into_iter()
		.chain(seeded.entries.into_values())
	{
		if current
			.get(&entry.id)
			.is_none_or(|newest| version(newest) < version(&entry))
		{
			current.insert(entry.id.clone(), entry);
		}
	}
	current
}

#[tokio::test]
async fn new_and_system_definitions_use_the_latest_policies() {
	let system = current_system_definitions().await;
	assert_eq!(system[conductor::ID].version, conductor::VERSION);
	assert_eq!(system[configurator::ID].version, configurator::VERSION);
	let registered = registered().await;

	let found: BTreeSet<(&str, &str)> = registered
		.iter()
		.map(|(subject, entry)| (*subject, entry))
		.chain(system.iter().map(|(id, entry)| (id.as_str(), entry)))
		.flat_map(|(subject, entry)| lag(entry).into_iter().map(move |policy| (subject, policy)))
		.collect();

	let phased: BTreeSet<_> = PHASED
		.iter()
		.map(|(subject, policy, _)| (*subject, *policy))
		.collect();
	let unexpected: Vec<_> = found.difference(&phased).collect();
	assert!(
		unexpected.is_empty(),
		"these definitions lag behind the latest policy; pin it at registration, or publish a new version of the system definition: {unexpected:?}"
	);
	let stale: Vec<_> = PHASED
		.iter()
		.filter(|(subject, policy, _)| !found.contains(&(*subject, *policy)))
		.collect();
	assert!(
		stale.is_empty(),
		"these PHASED entries no longer lag; delete them: {stale:?}"
	);
}

/// What the classification of the fields promises is what registration does.
#[tokio::test]
async fn registration_writes_exactly_the_policies_classified_as_pinned() {
	let registered = registered().await;
	let config = |subject: &str| {
		&registered
			.iter()
			.find(|(name, _)| *name == subject)
			.unwrap()
			.1
			.config
	};
	for (subject, config, table) in [
		(AGENT, config(AGENT), AGENT_REGISTRATION),
		(MODEL, config(MODEL), MODEL_REGISTRATION),
		(
			SOURCE,
			&config(SOURCE)["context_source"],
			SOURCE_REGISTRATION,
		),
	] {
		for (field, class) in table {
			match class {
				OnRegister::Pinned(latest) => {
					assert_eq!(config.get(*field), Some(&latest()), "{subject} {field}");
				}
				OnRegister::Unpinned => {
					assert_eq!(config.get(*field), None, "{subject} {field}");
					assert!(
						PHASED
							.iter()
							.any(|(name, policy, _)| *name == subject && policy == field),
						"{subject} {field} is unpinned without an Issue"
					);
				}
				OnRegister::Authored | OnRegister::Derived => {}
			}
		}
	}
	// A Source that declares nothing keeps its adapter's own behavior.
	assert_eq!(config(UNDECLARED_SOURCE).get("context_source"), None);
}
