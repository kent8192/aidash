// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Paid acceptance against OpenRouter itself (ADR 0251, #2139): the real
//! adapter, Capability Token issuer and HTTP Broker carry a tool loop over both
//! wire APIs. It never runs by default. Run it with `OPENROUTER_API_KEY` set:
//!
//! ```text
//! cargo test -p aidash-broker --lib cloud::live -- --ignored --nocapture
//! ```
//!
//! It prints token counts and costs, never prompts or the key.
use super::*;
use aidash_domain::{
	context::{Context as RunContext, ContextEvent},
	data_protection::Level,
	model::{ModelConfig, ReasoningEffort, WireApi},
	projection::{CacheScope, native::native_context},
	provider::{InputFormat, ModelContext, ModelRequest, ToolSpec},
};
use aidash_integrations::inference::{CacheSaltKey, CacheSaltKeys};

const PEOPLE: [(&str, &str); 3] = [
	("Monday", "Kavya"),
	("Tuesday", "Nils"),
	("Wednesday", "Farid"),
];

fn key() -> String {
	std::env::var("OPENROUTER_API_KEY").expect("OPENROUTER_API_KEY")
}

struct EnvironmentKey;
#[async_trait]
impl KeyMaterialSource for EnvironmentKey {
	async fn access(
		&self,
		_: TenantId,
		_: &str,
		_: &str,
	) -> Result<SecretString, KeyMaterialError> {
		Ok(key().into())
	}
}

async fn cloud(level: Level) -> Cloud {
	let mut cloud = Cloud::with_upstream(
		Fixture::new().await,
		Arc::new(EnvironmentKey),
		HashMap::from([(
			"openrouter".to_owned(),
			Provider::Openrouter.base_url().to_owned(),
		)]),
		false,
		Duration::from_secs(120),
		100,
		100.0,
	)
	.await;
	cloud.context.data_protection.level = level;
	cloud
}

/// What a new registration of this model stores, but over `wire_api`. The Cache
/// Mode is the one its Chat definition gets, so both APIs compare alike and a
/// model whose default is still `chat` can be measured over Responses too.
fn config(cloud: &Cloud, model: &str, wire_api: WireApi) -> ModelConfig {
	let mut config = cloud.config();
	config.model_id = model.into();
	config.modalities = vec!["text".into()];
	config.streaming = None;
	config.request_timeout_secs = Some(120);
	config.reasoning_effort = Some(ReasoningEffort::Medium);
	config.context_window = 128_000;
	config.provider_max_output_tokens = Some(2000);
	config.wire_api = Some(WireApi::Chat);
	config.cache_mode = config
		.explicit_cache_by_default()
		.then_some(aidash_domain::model::CacheMode::Explicit);
	config.wire_api = Some(wire_api);
	config
}

/// Enough plain prose to pass every family's minimum cacheable prefix.
fn instructions() -> String {
	let mut text = String::from(
		"You help an office team. When asked who is on duty, call duty_lookup for one day at a \
		 time, one call per reply, and answer only after every day was looked up.\n",
	);
	for line in 0..420 {
		text.push_str(&format!(
			"Note {line}: the team reviewed the plan for room {} and moved the delivery to week {}.\n",
			line * 7 % 97,
			line * 5 % 52,
		));
	}
	text
}

fn provider(
	cloud: &Cloud,
	config: ModelConfig,
	secret: &str,
) -> Arc<dyn aidash_application::ports::ModelProvider> {
	let context = cloud.context_for(&config.model_id);
	aidash_integrations::inference::salted_provider(
		clients(reqwest::Client::new()),
		config,
		cloud.access.clone(),
		context,
		Some(
			CacheSaltKeys::new(
				&[CacheSaltKey {
					version: 1,
					secret: secret.into(),
				}],
				1,
			)
			.unwrap(),
		),
	)
	.unwrap()
}

/// Every step reads what the previous one read and wrote on routes with
/// breakpoints, whichever API carries it. OpenRouter now and then moves a
/// GPT conversation to another provider, which writes the prefix again, so one
/// such step per loop passes.
/// Gemini caches on its own and unevenly, so its numbers are only printed.
#[rstest::rstest]
#[case::haiku("anthropic/claude-haiku-5.5", Level::ZeroDataRetention)]
#[case::sonnet("anthropic/claude-sonnet-5.6", Level::ZeroDataRetention)]
#[case::luna("openai/gpt-6-luna", Level::SafetyRetention)]
#[case::terra("openai/gpt-6.1-terra", Level::SafetyRetention)]
#[case::flash("google/gemini-3.8-flash", Level::SafetyRetention)]
#[case::hydrogen("google/gemini-4-hydrogen", Level::SafetyRetention)]
#[tokio::test]
#[ignore = "paid OpenRouter calls; needs OPENROUTER_API_KEY"]
async fn a_tool_loop_passes_the_broker_and_reuses_its_cache_over_both_apis(
	#[case] model: &str,
	#[case] level: Level,
) {
	for wire_api in [WireApi::Chat, WireApi::Responses] {
		// Arrange: a new salt secret, so nothing is warm from an earlier run.
		let cloud = cloud(level).await;
		let config = config(&cloud, model, wire_api);
		let explicit = config.cache_mode.is_some();
		let input_format = InputFormat::for_model(&config);
		let provider = provider(&cloud, config, &Uuid::new_v4().to_string());
		let mut run = RunContext::default();
		let mut cached = 0;
		let mut answer = None;
		let mut replayed = 0;
		let mut misses = 0;
		// Act
		for step in 1..=5 {
			let response = aidash_application::OutsideTx::with_owner(
				aidash_application::OutsideTx::with_root(
					|_| {},
					async |outside| {
						provider
							.infer(
								outside,
								ModelRequest {
									instructions: instructions(),
									context: ModelContext::Native(native_context(
										&run,
										&json!({"task":"Who is on duty on Monday, Tuesday and Wednesday?","step":step}),
									)),
									tools: vec![ToolSpec {
										name: "duty_lookup".into(),
										description: "Who is on duty on one day".into(),
										parameters: json!({"type":"object","properties":{"day":{"type":"string"}},
								"required":["day"],"additionalProperties":false}),
									}],
									max_output_tokens: Some(2000),
									cache_scope: Some(CacheScope {
										workspace_id: active_run().workspace_id,
										key_version: 1,
									}),
									cache_breakpoints: explicit,
									routing_run: cloud.context.run.map(|run| run.run_id.get()),
									input_format,
									..Cloud::request()
								},
								&NoProgress,
							)
							.await
					},
				),
			)
			.await
			.unwrap_or_else(|error| panic!("{model} {wire_api:?} step {step}: {error:?}"));
			let usage = &response.reported;
			println!(
				"{model} {wire_api:?} step {step}: input {:?} read {:?} write {:?} output {:?} cost {:?} calls {} earlier turns with reasoning {replayed} generation {:?}",
				usage.input_tokens,
				usage.cache_read_tokens,
				usage.cache_write_tokens,
				usage.output_tokens,
				usage.cost,
				response.tool_calls.len(),
				usage
					.provider_identity
					.as_ref()
					.and_then(|identity| identity.provider_request_id.as_deref()),
			);
			replayed += usize::from(response.reasoning.is_some());
			// Assert: usage arrives and the cached prefix only grows.
			assert!(response.usage_complete && usage.cost.is_some());
			let read = usage.cache_read_tokens.unwrap_or_default();
			if explicit {
				misses += usize::from(read < cached);
				cached = read + usage.cache_write_tokens.unwrap_or_default();
				assert!(cached > 0);
			}
			run.push(ContextEvent::Assistant {
				epoch: step,
				calls: response
					.tool_calls
					.iter()
					.map(|call| call.id.clone())
					.collect(),
				text: response.text.clone(),
				provider_activity: response.provider_activity,
				reasoning: response.reasoning,
			});
			if response.tool_calls.is_empty() {
				answer = Some(response.text);
				break;
			}
			for call in response.tool_calls {
				let day = call.arguments["day"].as_str().unwrap_or_default();
				let person = PEOPLE
					.iter()
					.find(|(name, _)| *name == day)
					.map(|(_, person)| *person);
				run.push(ContextEvent::Tool {
					result: json!({"day":day,"on_duty":person}),
					call,
					media: None,
				});
			}
		}
		println!("{model} {wire_api:?} misses {misses}");
		assert!(misses <= 1, "{model} {wire_api:?} missed {misses} times");
		let answer = answer.expect("a final answer within five steps");
		for (_, person) in PEOPLE {
			assert!(answer.contains(person), "{model} {wire_api:?}: {answer}");
		}
		let key = key();
		let logs = cloud.fixture.logs.0.lock().unwrap();
		assert!(!logs.is_empty() && logs.iter().all(|line| !line.contains(&key)));
	}
}

/// Gemini has Safety Retention routes only, so a Workspace that asks for strict
/// zero data retention is refused before any inference, over either API.
#[rstest::rstest]
#[case::chat(WireApi::Chat)]
#[case::responses(WireApi::Responses)]
#[tokio::test]
#[ignore = "reads OpenRouter's live ZDR catalog; needs OPENROUTER_API_KEY"]
async fn strict_retention_refuses_a_model_without_a_strict_route(#[case] wire_api: WireApi) {
	let cloud = cloud(Level::ZeroDataRetention).await;
	let config = config(&cloud, "google/gemini-3.8-flash", wire_api);
	let input_format = InputFormat::for_model(&config);
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider(&cloud, config, "unused")
					.infer(
						outside,
						ModelRequest {
							input_format,
							..Cloud::request()
						},
						&NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(
		matches!(
			error,
			aidash_integrations::Error::DataProtectionRoute { .. }
		),
		"{error:?}"
	);
	assert!(
		cloud
			.signer
			.claims
			.lock()
			.unwrap()
			.iter()
			.all(|claims| claims.ops == [Operation::Discovery])
	);
}
