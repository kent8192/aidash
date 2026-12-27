//! Credential-free, bounded access to the public OpenRouter catalog.
use aidash_application::{
	Result,
	ports::ModelCatalog,
	provider_access::{Context, Inference, Operation, ProviderAccess, Source},
};
use aidash_domain::catalog::{CatalogModel, ZdrRoutes, eligible};
use async_trait::async_trait;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use std::time::Duration;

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
	let mut discovery = context.clone();
	discovery.inference = Some(Inference {
		model: model.to_owned(),
		operations: vec![Operation::Discovery],
		max_output_tokens: Some(1),
		cache_breakpoints: false,
		extended_cache_ttl: false,
		provider_tools: Vec::new(),
		call: None,
		hosts: Vec::new(),
	});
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
	async fn zdr(&self) -> Result<Vec<serde_json::Value>> {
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
		Ok(catalog.data)
	}
}

#[derive(Deserialize)]
struct Zdr {
	data: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Catalog {
	data: Vec<CatalogModel>,
}

#[async_trait]
impl ModelCatalog for OpenRouterCatalog {
	async fn models(&self) -> Result<Vec<CatalogModel>> {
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
	async fn zero_data_retention(&self) -> Result<std::collections::BTreeMap<String, ZdrRoutes>> {
		let zdr = self.zdr().await?;
		Ok(zdr
			.iter()
			.filter_map(|entry| entry["model_id"].as_str())
			.map(|model| (model.to_owned(), ZdrRoutes::of(&zdr, model)))
			.collect())
	}
}
