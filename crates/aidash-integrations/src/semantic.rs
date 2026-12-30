//! Explicit embedding adapter. PostgreSQL storage belongs to the native repository.
use crate::{Error, Result, keyless::Clients};
use aidash_application::provider_access::{Context, Inference, Operation, ProviderAccess, Source};
use aidash_application::{
	OutsideTx,
	outside_tx::drive_index::DrivePersonalIndexSend,
	ports::{EmbeddingProvider, semantic::embedding::EmbeddingDispatch},
};
use aidash_domain::semantic::{Embedding, EmbeddingConfig};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use secrecy::ExposeSecret;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Own the connection pool with the node runtime. A process-global pool can
/// retain dispatch tasks from a runtime that has already shut down.
pub fn client() -> Result<reqwest::Client> {
	reqwest::Client::builder()
		.timeout(TIMEOUT)
		.connect_timeout(CONNECT_TIMEOUT)
		.redirect(reqwest::redirect::Policy::none())
		.user_agent(crate::USER_AGENT)
		.build()
		.map_err(crate::http_error)
}
/// [`client`] paired with a public-only client for Keyless endpoints (ADR 0036).
pub fn clients() -> Result<Clients> {
	Clients::new(client()?, TIMEOUT, CONNECT_TIMEOUT)
}
fn request(
	client: &reqwest::Client,
	method: reqwest::Method,
	endpoint: &str,
	path: &str,
) -> Result<reqwest::RequestBuilder> {
	crate::validate_endpoint(endpoint)?;
	Ok(client.request(method, format!("{}{path}", endpoint.trim_end_matches('/'))))
}

fn embedding_model_missing(status: u16, body: Option<&Value>, raw: Option<&[u8]>) -> bool {
	if !matches!(status, 400 | 404) {
		return false;
	}
	let structured = body.is_some_and(|body| {
		let error = &body["error"];
		let code = error["code"].as_str().unwrap_or_default();
		let message = error["message"]
			.as_str()
			.unwrap_or_default()
			.to_ascii_lowercase();
		code.eq_ignore_ascii_case("model_not_found")
			|| (status == 404
				&& message.contains("model")
				&& (message.contains("not found") || message.contains("does not exist")))
	});
	structured
		|| (status == 404
			&& body.is_none()
			&& raw.is_some_and(|raw| {
				let message = String::from_utf8_lossy(raw).to_ascii_lowercase();
				message.contains("model")
					&& (message.contains("not found") || message.contains("does not exist"))
			}))
}
/// A validated, resolved embedding request ready for a single HTTP send.
pub struct PreparedEmbedding {
	call: reqwest::RequestBuilder,
	config: EmbeddingConfig,
	data_protection: aidash_domain::data_protection::DataProtection,
}

impl PreparedEmbedding {
	/// The data-protection decision resolved before sending.
	pub fn data_protection(&self) -> &aidash_domain::data_protection::DataProtection {
		&self.data_protection
	}

	/// Send the prepared request outside any database transaction.
	pub async fn send(
		self,
		outside: &mut OutsideTx,
		dispatch: Option<&dyn EmbeddingDispatch>,
	) -> Result<Embedding> {
		// Both sides of the send store their record in a transaction, which a
		// deadline over the call waits for (ADR 0234).
		if let Some(dispatch) = dispatch {
			dispatch.begin(Some(&mut *outside)).await?;
			if outside.deadline_passed() {
				// Nothing is sent any more, so nothing was charged.
				dispatch.withdraw(Some(&mut *outside)).await?;
			}
		}
		let raw = outside
			.exclusive(async || Self::send_raw(self.call, &self.config).await)
			.await?;
		let embedding = Self::decode_response(&self.config, raw)?;
		if let Some(dispatch) = dispatch {
			dispatch.received(Some(outside), &embedding.vector).await?;
		}
		Ok(embedding)
	}

	/// Single-use send for Drive personal indexing (#1908). Consumes both the
	/// prepared request and the single-use exception token without issuing or
	/// borrowing an [`OutsideTx`].
	pub async fn send_once_for_drive_index(
		self,
		token: DrivePersonalIndexSend,
		dispatch: Option<&dyn EmbeddingDispatch>,
	) -> Result<Embedding> {
		if let Some(dispatch) = dispatch {
			dispatch.begin(None).await?;
		}
		token.consume();
		let raw = Self::send_raw(self.call, &self.config).await?;
		let embedding = Self::decode_response(&self.config, raw)?;
		if let Some(dispatch) = dispatch {
			dispatch.received(None, &embedding.vector).await?;
		}
		Ok(embedding)
	}

	async fn send_raw(call: reqwest::RequestBuilder, config: &EmbeddingConfig) -> Result<Vec<u8>> {
		let response = call.send().await.map_err(crate::keyless::send_error)?;
		if !response.status().is_success() {
			let status = response.status().as_u16();
			let raw = crate::response::within(response, 16_384)
				.await
				.ok()
				.and_then(|value| value.ok());
			let body = raw
				.as_deref()
				.and_then(|raw| serde_json::from_slice::<Value>(raw).ok());
			if config.provider_credential.is_some()
				&& let Some(error) = crate::response::capability_failure(status, body.as_ref())
			{
				return Err(error);
			}
			use aidash_domain::semantic::Failure;
			if embedding_model_missing(status, body.as_ref(), raw.as_deref()) {
				return Err(Error::RemoteSemantic(Failure::EmbeddingModelNotFound));
			}
			return Err(Error::RemoteSemantic(match status {
				408 | 429 | 500..=599 => Failure::Unavailable,
				401..=403 => Failure::Configuration,
				_ => Failure::ProviderContract,
			}));
		}
		// A body whose transfer fails stays an `External` outage, like a failed
		// send; a body over the bound or not the declared JSON breaks the contract.
		crate::response::within(response, 1_048_576)
			.await?
			.map_err(|_| Error::RemoteSemantic(aidash_domain::semantic::Failure::ProviderContract))
	}

	fn decode_response(config: &EmbeddingConfig, body: Vec<u8>) -> Result<Embedding> {
		#[derive(Deserialize)]
		struct EmbeddingDatum {
			index: usize,
			embedding: Vec<f32>,
		}
		#[derive(Deserialize)]
		struct Embeddings {
			model: String,
			data: Vec<EmbeddingDatum>,
		}
		let value: Value = serde_json::from_slice(&body).map_err(|_| {
			Error::RemoteSemantic(aidash_domain::semantic::Failure::ProviderContract)
		})?;
		let prompt = value["usage"]["prompt_tokens"].as_u64();
		let total = value["usage"]["total_tokens"].as_u64();
		let tokens = prompt.filter(|count| *count > 0 && Some(*count) == total);
		let output: Embeddings = serde_json::from_value(value).map_err(|_| {
			Error::RemoteSemantic(aidash_domain::semantic::Failure::ProviderContract)
		})?;
		// OpenRouter can return Google's native name for this requested model.
		let model_matches = output.model == config.model
			|| (config.provider == "openrouter"
				&& config.model == "google/gemini-embedding-2"
				&& output.model == "gemini-embedding-2");
		if !model_matches || output.data.len() != 1 || output.data[0].index != 0 {
			return Err(Error::RemoteSemantic(
				aidash_domain::semantic::Failure::ProviderContract,
			));
		}
		let vector = output
			.data
			.into_iter()
			.next()
			.expect("validated length")
			.embedding;
		let magnitude: f64 = vector.iter().map(|x| f64::from(*x).powi(2)).sum();
		if vector.len() != config.dimensions
			|| vector.iter().any(|x| !x.is_finite())
			|| !magnitude.is_finite()
			|| magnitude <= 0.0
		{
			return Err(Error::RemoteSemantic(
				aidash_domain::semantic::Failure::ProviderContract,
			));
		}
		Ok(Embedding { vector, tokens })
	}
}

pub async fn embed(
	outside: &mut OutsideTx,
	access: &dyn ProviderAccess,
	context: &Context,
	clients: &Clients,
	config: &EmbeddingConfig,
	text: &str,
) -> Result<Embedding> {
	embed_input(
		outside,
		access,
		context,
		clients,
		config,
		aidash_domain::semantic::EmbeddingInput::Text(text),
	)
	.await
}

pub async fn embed_input(
	outside: &mut OutsideTx,
	access: &dyn ProviderAccess,
	context: &Context,
	clients: &Clients,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
) -> Result<Embedding> {
	let prepared = prepare_embed_input(outside, access, context, clients, config, input).await?;
	prepared.send(outside, None).await
}

pub async fn prepare_embed_input(
	outside: &mut OutsideTx,
	access: &dyn ProviderAccess,
	context: &Context,
	clients: &Clients,
	config: &EmbeddingConfig,
	input: aidash_domain::semantic::EmbeddingInput<'_>,
) -> Result<PreparedEmbedding> {
	input.validate(config)?;
	let request_input = match input {
		aidash_domain::semantic::EmbeddingInput::Text(text) => json!(text),
		aidash_domain::semantic::EmbeddingInput::Image { media_type, bytes } => {
			json!([{"content":[{"type":"image_url","image_url":{"url":format!("data:{media_type};base64,{}", STANDARD.encode(bytes))}}]}])
		}
		// One content with both parts yields one vector for the image and its
		// Image Description together.
		aidash_domain::semantic::EmbeddingInput::DescribedImage {
			text,
			media_type,
			bytes,
		} => {
			json!([{"content":[{"type":"text","text":text},{"type":"image_url","image_url":{"url":format!("data:{media_type};base64,{}", STANDARD.encode(bytes))}}]}])
		}
	};
	let mut body = json!({"model":config.model,"input":request_input,"encoding_format":"float"});
	if config.provider == "openrouter" {
		// Gemini defaults to 3072 dimensions unless the approved size is sent.
		body["dimensions"] = json!(config.dimensions);
	}
	let mut context = context.clone();
	context.inference = Some(Inference {
		provider_tools: vec![],
		model: config.model.clone(),
		operations: vec![Operation::Embeddings],
		max_output_tokens: Some(1),
		cache_breakpoints: false,
		extended_cache_ttl: false,
		call: None,
		hosts: vec![],
	});
	let context = crate::data_protection::context(outside, access, &context).await?;
	if config.provider == "openrouter" {
		let source = Source::configured(&config.provider_credential, &None);
		let routes = crate::data_protection::zdr_routes(
			outside,
			access,
			&context,
			clients,
			&config.endpoint,
			&source,
			&config.model,
		)
		.await
		.map_err(|error| match error {
			Error::DataProtectionRoute { .. } => {
				Error::RemoteSemantic(aidash_domain::semantic::Failure::DataProtection)
			}
			error => error,
		})?;
		body["provider"] = context.data_protection.requirement().provider();
		if !routes.is_empty() {
			body["provider"]["only"] = json!(routes);
			body["provider"]["allow_fallbacks"] = json!(true);
		}
	}
	let resolved = access
		.resolve(
			outside,
			&context,
			&config.endpoint,
			&Source::configured(&config.provider_credential, &None),
		)
		.await?;
	let mut call = request(
		clients.select(&resolved)?,
		reqwest::Method::POST,
		&resolved.endpoint,
		"/embeddings",
	)?
	.json(&body);
	if !resolved.bearer.expose_secret().is_empty() {
		call = call.bearer_auth(resolved.bearer.expose_secret());
	}
	Ok(PreparedEmbedding {
		call,
		config: config.clone(),
		data_protection: context.data_protection,
	})
}

#[derive(Clone)]
pub struct SemanticClient {
	pub dispatch: Option<Arc<dyn EmbeddingDispatch>>,
	pub clients: Clients,
	pub access: Arc<dyn ProviderAccess>,
	pub context: Context,
}

impl SemanticClient {
	pub async fn prepare_embed(
		&self,
		outside: &mut OutsideTx,
		config: &EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> Result<PreparedEmbedding> {
		prepare_embed_input(
			outside,
			self.access.as_ref(),
			&self.context,
			&self.clients,
			config,
			input,
		)
		.await
	}
}

#[async_trait]
impl EmbeddingProvider for SemanticClient {
	async fn embed(
		&self,
		outside: &mut OutsideTx,
		config: &EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> Result<Embedding> {
		let prepared = self.prepare_embed(outside, config, input).await?;
		prepared.send(outside, self.dispatch.as_deref()).await
	}
}

#[cfg(test)]
mod tests;
