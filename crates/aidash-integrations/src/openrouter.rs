//! Credential-free, bounded access to the public OpenRouter catalog.
use aidash_application::{
	Result,
	provider_access::{Context, ProviderAccess, Source},
};
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

/// Discover the model under the bound credential's current OpenRouter
/// guardrails. The request has no inference body and consumes no model tokens.
pub async fn structured_output_available(
	outside: &mut aidash_application::OutsideTx,
	clients: &crate::keyless::Clients,
	access: &dyn ProviderAccess,
	context: &Context,
	model: &str,
) -> Result<bool> {
	let provider = aidash_domain::provider_credentials::Provider::Openrouter;
	let discovery = crate::inference::discovery_context(context, model)?;
	let access = access
		.resolve(
			outside,
			&discovery,
			provider.base_url(),
			&Source::Tenant {
				provider: provider.id().to_owned(),
			},
		)
		.await?;
	let request = clients
		.select(&access)?
		.get(format!(
			"{}/models/user",
			access.endpoint.trim_end_matches('/')
		))
		.bearer_auth(access.bearer.expose_secret())
		.timeout(Duration::from_secs(8));
	let catalog: Option<CredentialCatalog> = outside
		.exclusive(async || {
			let response = request.send().await.map_err(crate::keyless::send_error)?;
			if !response.status().is_success() {
				return Ok(None);
			}
			crate::response::json(response, 8 * 1024 * 1024)
				.await
				.map(Some)
		})
		.await?;
	let Some(catalog) = catalog else {
		return Ok(false);
	};
	Ok(catalog.data.iter().any(|entry| {
		entry.id == model
			&& entry
				.supported_parameters
				.as_ref()
				.is_some_and(|parameters| {
					parameters
						.iter()
						.any(|parameter| parameter == "structured_outputs")
				})
	}))
}

#[derive(Deserialize)]
struct CredentialCatalog {
	data: Vec<CredentialModel>,
}

#[derive(Deserialize)]
struct CredentialModel {
	id: String,
	supported_parameters: Option<Vec<String>>,
}

pub struct OpenRouterCatalog {
	client: reqwest::Client,
	base_url: String,
}

impl OpenRouterCatalog {
	pub fn new(client: reqwest::Client) -> Self {
		Self {
			client,
			base_url: "https://openrouter.ai/api/v1".into(),
		}
	}
	#[cfg(feature = "test-support")]
	pub fn with_base_url_for_test(mut self, base_url: String) -> Self {
		self.base_url = base_url;
		self
	}
	pub async fn zero_data_retention(&self) -> Result<BTreeMap<String, ZdrRoutes>> {
		let response = self
			.client
			.get(format!("{}/endpoints/zdr", self.base_url))
			.timeout(Duration::from_secs(15))
			.send()
			.await
			.map_err(crate::http_error)?
			.error_for_status()
			.map_err(crate::http_error)?;
		let catalog: Zdr = crate::response::json(response, 8 * 1024 * 1024).await?;
		let mut models = BTreeMap::<String, Vec<_>>::new();
		for entry in catalog.data {
			if let Some(model) = entry["model_id"].as_str() {
				models.entry(model.to_owned()).or_default().push(entry);
			}
		}
		Ok(models
			.into_iter()
			.map(|(model, entries)| {
				let routes = ZdrRoutes::of(&entries, &model);
				(model, routes)
			})
			.collect())
	}
}

#[derive(Deserialize)]
pub(crate) struct Zdr {
	pub(crate) data: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Catalog {
	data: Vec<CatalogModel>,
}

impl OpenRouterCatalog {
	pub async fn models(&self) -> Result<Vec<CatalogModel>> {
		let response = self
			.client
			.get(format!("{}/models", self.base_url))
			.timeout(Duration::from_secs(15))
			.send()
			.await
			.map_err(crate::http_error)?
			.error_for_status()
			.map_err(crate::http_error)?;
		let catalog: Catalog = crate::response::json(response, 8 * 1024 * 1024).await?;
		Ok(eligible(catalog.data))
	}
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogModel {
	pub id: String,
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub created: Option<i64>,
	pub context_length: usize,
	#[serde(default)]
	pub top_provider: Option<TopProvider>,
	pub pricing: Pricing,
	pub architecture: Architecture,
	#[serde(default)]
	pub supported_parameters: Vec<String>,
	pub reasoning: Option<ReasoningOptions>,
	/// What OpenRouter's ZDR catalog offers this model; absent when the
	/// catalog could not be read. The picker uses it to say which Data
	/// Protection Levels the model can meet (#963).
	#[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
	pub zero_data_retention: Option<ZdrRoutes>,
}

/// The routes OpenRouter's ZDR catalog lists for one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ZdrRoutes {
	/// At least one route meets strict zero data retention.
	Strict,
	/// Every route keeps content to prevent abuse: usable up to Safety
	/// Retention, never at Zero Data Retention.
	SafetyRetentionOnly,
	/// No route at all: usable only at No Restriction and No Training.
	None,
}
impl ZdrRoutes {
	pub fn of(catalog: &[serde_json::Value], model: &str) -> Self {
		use aidash_domain::data_protection::{Requirement, admitted_routes};
		if admitted_routes(catalog, model, Requirement::Zdr).is_ok() {
			Self::Strict
		} else if admitted_routes(catalog, model, Requirement::SafetyRetention).is_ok() {
			Self::SafetyRetentionOnly
		} else {
			Self::None
		}
	}
	/// Whether a call held to `level` can use the model.
	pub fn meets(self, level: aidash_domain::data_protection::Level) -> bool {
		use aidash_domain::data_protection::Level;
		match level {
			Level::NoRestriction | Level::NoTraining => true,
			Level::SafetyRetention => self != Self::None,
			Level::ZeroDataRetention => self == Self::Strict,
		}
	}
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TopProvider {
	pub max_completion_tokens: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Pricing {
	pub prompt: String,
	pub completion: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Architecture {
	pub input_modalities: Vec<String>,
	pub output_modalities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReasoningOptions {
	// Absent means no effort selector; explicit null means all gateway levels.
	#[serde(default, deserialize_with = "supported_efforts")]
	pub supported_efforts: Option<Vec<String>>,
	pub default_effort: Option<String>,
	#[serde(default)]
	pub mandatory: bool,
}

fn supported_efforts<'de, D: serde::Deserializer<'de>>(
	deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
	Ok(Some(
		Option::<Vec<String>>::deserialize(deserializer)?.unwrap_or_else(|| {
			["max", "xhigh", "high", "medium", "low", "minimal", "none"]
				.into_iter()
				.map(str::to_owned)
				.collect()
		}),
	))
}

fn eligible(models: Vec<CatalogModel>) -> Vec<CatalogModel> {
	let mut models: Vec<_> = models
		.into_iter()
		.filter(|m| {
			aidash_domain::provider_credentials::validate_model_id(&m.id).is_ok()
				&& m.context_length >= 2048
				&& m.top_provider
					.as_ref()
					.and_then(|p| p.max_completion_tokens)
					.is_some_and(|tokens| tokens > 0 && tokens as usize <= m.context_length)
				&& m.architecture.input_modalities.iter().any(|v| v == "text")
				&& m.architecture.output_modalities.iter().any(|v| v == "text")
				&& m.supported_parameters.iter().any(|v| v == "tools")
		})
		.collect();
	models.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
	models
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[rstest::rstest]
	fn reasoning_distinguishes_missing_and_unrestricted_efforts() {
		let absent: ReasoningOptions = serde_json::from_value(json!({"mandatory":true})).unwrap();
		assert!(absent.supported_efforts.is_none());
		let unrestricted: ReasoningOptions =
			serde_json::from_value(json!({"supported_efforts":null})).unwrap();
		assert_eq!(unrestricted.supported_efforts.unwrap().len(), 7);
		let restricted: ReasoningOptions =
			serde_json::from_value(json!({"supported_efforts":["high","low"],"mandatory":true}))
				.unwrap();
		assert_eq!(restricted.supported_efforts.unwrap(), vec!["high", "low"]);
		assert!(restricted.mandatory);
	}

	#[rstest::rstest]
	fn catalog_only_offers_models_usable_by_agents() {
		let model = json!({
			"id":"vendor/model", "name":"Text model", "context_length":32768,
			"top_provider":{"max_completion_tokens":8192},
			"pricing":{"prompt":"0.000001","completion":"0.000002"},
			"architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
			"supported_parameters":["tools"],"zero_data_retention":"strict"
		});
		let mut without_tools = model.clone();
		without_tools["supported_parameters"] = json!([]);
		let mut image_only = model.clone();
		image_only["architecture"]["output_modalities"] = json!(["image"]);
		let mut short_context = model.clone();
		short_context["context_length"] = json!(1024);
		let catalog: Catalog = serde_json::from_value(
			json!({"data":[without_tools, model, image_only, short_context]}),
		)
		.unwrap();
		let result = eligible(catalog.data);
		assert_eq!(result.len(), 1);
		assert_eq!(result[0].id, "vendor/model");
		assert_eq!(result[0].zero_data_retention, None);
		assert_eq!(result[0].pricing.prompt, "0.000001");
		assert_eq!(
			result[0]
				.top_provider
				.as_ref()
				.unwrap()
				.max_completion_tokens,
			Some(8192)
		);
	}

	#[rstest::rstest]
	fn catalog_rejects_models_without_a_known_output_limit() {
		let mut unknown_limit = json!({
			"id":"vendor/model", "name":"Text model", "context_length":32768,
			"pricing":{"prompt":"0.000001","completion":"0.000002"},
			"architecture":{"input_modalities":["text"],"output_modalities":["text"]},
			"supported_parameters":["tools"]
		});
		unknown_limit["top_provider"] = json!({"max_completion_tokens":null});
		let catalog: Catalog = serde_json::from_value(json!({"data":[unknown_limit]})).unwrap();
		assert!(eligible(catalog.data).is_empty());
	}

	#[rstest::rstest]
	fn catalog_rejects_output_limits_larger_than_the_context_window() {
		let catalog: Catalog = serde_json::from_value(json!({"data":[{
			"id":"vendor/model", "name":"Text model", "context_length":32768,
			"top_provider":{"max_completion_tokens":65536},
			"pricing":{"prompt":"0.000001","completion":"0.000002"},
			"architecture":{"input_modalities":["text"],"output_modalities":["text"]},
			"supported_parameters":["tools"]
		}]}))
		.unwrap();
		assert!(eligible(catalog.data).is_empty());
	}
}

#[cfg(all(test, feature = "test-support"))]
mod catalog_tests {
	use super::{
		Context, OpenRouterCatalog, ProviderAccess, Result, Source, ZdrRoutes,
		structured_output_available,
	};
	use aidash_application::{
		OutsideTx,
		provider_access::{Access, Operation},
	};
	use aidash_domain::data_protection::Level;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use serde_json::json;
	use uuid::Uuid;

	#[tokio::test]
	async fn public_catalog_separates_model_capabilities_from_route_retention() {
		let server = MockServiceWorker::new();
		let text = |id: &str| {
			json!({
				"id": id, "name": "Identical label", "context_length": 4096,
				"top_provider":{"max_completion_tokens":2048},
				"pricing":{"prompt":"0","completion":"0"},
				"architecture":{"input_modalities":["text"],"output_modalities":["text"]},
				"supported_parameters":["tools"]
			})
		};
		server.handle(rest::get("/models").respond(MockResponse::json(json!({
			"data": [text("fixture/b"), text("fixture/a")]
		}))));
		server.handle(
			rest::get("/endpoints/zdr").respond(MockResponse::json(json!({"data":[
				{"model_id":"fixture/a","tag":"shared","safety_retention":false},
				{"model_id":"fixture/a","tag":"shared/child","safety_retention":true},
				{"model_id":"fixture/b","tag":"shared","safety_retention":false},
				{"model_id":"fixture/c","safety_retention":false},
				{"tag":"missing-model"}
			]}))),
		);
		server.start().await;
		let catalog =
			OpenRouterCatalog::new(reqwest::Client::new()).with_base_url_for_test(server.url());
		let models = catalog.models().await.unwrap();
		assert_eq!(
			models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
			["fixture/a", "fixture/b"]
		);
		let routes = catalog.zero_data_retention().await.unwrap();
		assert_eq!(routes.len(), 3);
		assert_eq!(routes["fixture/a"], ZdrRoutes::SafetyRetentionOnly);
		assert!(routes["fixture/a"].meets(Level::SafetyRetention));
		assert!(!routes["fixture/a"].meets(Level::ZeroDataRetention));
		assert!(routes["fixture/b"].meets(Level::ZeroDataRetention));
		assert_eq!(routes["fixture/c"], ZdrRoutes::None);
		assert!(!routes["fixture/c"].meets(Level::SafetyRetention));
		assert!(routes["fixture/c"].meets(Level::NoTraining));
		for path in ["/models", "/endpoints/zdr"] {
			let request = server.calls_to(path).last().unwrap();
			assert!(!request.headers.contains_key("authorization"));
		}
	}

	struct Discovery(String);

	#[async_trait::async_trait]
	impl ProviderAccess for Discovery {
		async fn resolve(
			&self,
			_: &mut OutsideTx,
			context: &Context,
			_: &str,
			source: &Source,
		) -> Result<Access> {
			assert!(matches!(source, Source::Tenant { provider } if provider == "openrouter"));
			let scope = context.inference.as_ref().unwrap();
			assert_eq!(scope.operations, [Operation::Discovery]);
			assert_eq!(scope.model, "fixture/wanted");
			assert_eq!(scope.max_output_tokens, Some(1));
			Ok(Access::direct(self.0.clone(), "fixture-grant".into()))
		}
		async fn check(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<()> {
			panic!("discovery must use the bound grant")
		}
	}

	#[rstest::rstest]
	#[case::supported(200, json!(["tools","structured_outputs"]), true)]
	#[case::another_model_only(200, json!(["tools"]), false)]
	#[case::unknown(200, json!(null), false)]
	#[case::refused(403, json!(["structured_outputs"]), false)]
	#[tokio::test]
	async fn discovery_needs_positive_evidence_for_the_admitted_model(
		#[case] status: u16,
		#[case] parameters: serde_json::Value,
		#[case] expected: bool,
	) {
		let server = MockServiceWorker::new();
		server.handle(
			rest::get("/models/user").respond(
				MockResponse::json(json!({"data":[
					{"id":"fixture/other","supported_parameters":["structured_outputs"]},
					{"id":"fixture/wanted","supported_parameters":parameters},
				]}))
				.with_status(status),
			),
		);
		server.start().await;
		let context = crate::inference::tests::run_context(Uuid::new_v4().into(), "fixture/wanted");
		let access = Discovery(server.url());
		let clients = crate::clients().unwrap();
		let result = OutsideTx::test_root(async |outside| {
			structured_output_available(outside, &clients, &access, &context, "fixture/wanted")
				.await
		})
		.await
		.unwrap();
		assert_eq!(result, expected);
		let requests = server.calls_to("/models/user");
		requests.assert_count(1);
		let request = requests.last().unwrap();
		assert_eq!(request.headers["authorization"], "Bearer fixture-grant");
		assert!(request.body.as_deref().unwrap_or_default().is_empty());
	}
}
