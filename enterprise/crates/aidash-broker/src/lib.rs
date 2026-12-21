// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Stateless Credential Broker: capability admission, fixed Provider Catalog and bounded relay.
use aidash_capability::{
	Claims, DataProtectionRequirement, Failure, KeyMaterialError, KeyMaterialSource, Operation,
	PublicKeys,
};
use aidash_domain::data_protection::Requirement;
use axum::{
	Router,
	body::{Body, Bytes, to_bytes},
	extract::{Request, State},
	http::{StatusCode, header},
	response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::{
	collections::HashMap,
	sync::{Arc, Mutex},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::time::Instant;

pub mod connection;
mod policy;
pub mod tenant_secret;
mod webhook;

const REQUEST_LIMIT: usize = 1024 * 1024;
// The application's 8 MiB raw-media allowance expands to about 11 MiB in base64.
// Leave bounded room for JSON framing and the approved text context as well.
const CHAT_REQUEST_LIMIT: usize = 16 * 1024 * 1024;
// A System One exchange carries the fitted history and one answer per question.
// Only the provider's capacity bounds either, so both directions share the chat
// request ceiling (ADR 0041).
const DECISION_LIMIT: usize = CHAT_REQUEST_LIMIT;
const ERROR_LIMIT: usize = 16 * 1024;
const MODEL_ACCESS_CATALOG_LIMIT: usize = 8 * 1024 * 1024;
const MODEL_ACCESS_CATALOG_PATH: &str = "v1/models/user";
const CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Config {
	pub issuer: String,
	pub audience: String,
	/// A canonical numeric project number, also used in IAM resource conditions.
	pub byok_project_number: String,
	pub secret_prefix: String,
	pub requests_per_second: f64,
	pub burst: u32,
	pub inference_deadline: Duration,
}
struct Cached {
	key: SecretString,
	since: Instant,
}
struct Bucket {
	tokens: f64,
	since: Instant,
}
/// One shared per-key token bucket for the Key Material and Tenant Secret
/// roles. Bookkeeping is bounded without keeping per-token state.
fn take_token<K: Eq + std::hash::Hash>(
	buckets: &Mutex<HashMap<K, Bucket>>,
	key: K,
	requests_per_second: f64,
	burst: u32,
) -> bool {
	let now = Instant::now();
	let mut buckets = buckets.lock().unwrap();
	buckets.retain(|_, b| now.duration_since(b.since) < Duration::from_secs(120));
	if buckets.len() >= 10000 && !buckets.contains_key(&key) {
		return false;
	}
	let b = buckets.entry(key).or_insert(Bucket {
		tokens: burst.into(),
		since: now,
	});
	b.tokens = (b.tokens + now.duration_since(b.since).as_secs_f64() * requests_per_second)
		.min(burst.into());
	b.since = now;
	if b.tokens < 1.0 {
		return false;
	}
	b.tokens -= 1.0;
	true
}
/// Structured audit values contain no request/response body, token or Key Material.
#[derive(Debug, serde::Serialize)]
pub struct Audit {
	pub jti: uuid::Uuid,
	pub subject: aidash_capability::TokenSubject,
	pub tenant: String,
	pub credential: uuid::Uuid,
	pub version: String,
	pub provider: String,
	pub model: String,
	pub operation: Operation,
	pub status: u16,
	pub latency_ms: u128,
	pub usage: Option<Value>,
}
pub trait AuditSink: Send + Sync {
	fn record(&self, audit: &Audit);
}
pub struct CloudLogging;
impl AuditSink for CloudLogging {
	fn record(&self, a: &Audit) {
		// Cloud Run collects this structured JSON stdout event as Cloud Logging.
		let count = |field| {
			a.usage
				.as_ref()
				.and_then(|usage| usage.get(field))
				.and_then(Value::as_u64)
		};
		let cost = a
			.usage
			.as_ref()
			.and_then(|usage| usage.get("cost"))
			.and_then(Value::as_f64);
		// System One reports `input_tokens`, `output_tokens` and `cost` instead.
		tracing::info!(jti = %a.jti, subject = ?a.subject, tenant = %a.tenant, credential = %a.credential, version = %a.version, provider = %a.provider, model = %a.model, operation = ?a.operation, status = a.status, latency_ms = a.latency_ms as u64, prompt_tokens = count("prompt_tokens"), completion_tokens = count("completion_tokens"), total_tokens = count("total_tokens"), input_tokens = count("input_tokens"), output_tokens = count("output_tokens"), cost, "provider_call");
	}
}
impl crate::tenant_secret::SecretCallSink for CloudLogging {
	fn record(&self, a: &crate::tenant_secret::SecretCallAudit) {
		// One structured stdout line per forwarded Tenant Secret call. It names
		// no value, header value or body.
		tracing::info!(tenant = %a.tenant, secret = %a.secret, version = %a.version, host = %a.host, path_sha256 = %a.path_sha256, method = %a.method, status = a.status, bytes_in = a.bytes_in, bytes_out = a.bytes_out, jti = %a.jti, subject = %a.subject, duration_ms = a.duration_ms as u64, "secret_call");
	}
}
/// OpenRouter's ZDR catalog per (API root, Tenant), with when it was read.
type ZdrCatalogs = HashMap<(String, String), (Instant, Arc<Vec<Value>>)>;
pub struct Broker {
	config: Config,
	keys: PublicKeys,
	source: Arc<dyn KeyMaterialSource>,
	audit: Arc<dyn AuditSink>,
	client: reqwest::Client,
	cache: Arc<Mutex<HashMap<(String, String), Cached>>>,
	buckets: Mutex<HashMap<uuid::Uuid, Bucket>>,
	catalog: HashMap<String, String>,
	/// OpenRouter's ZDR catalog per (API root, Tenant), read at most every 30 s.
	zdr_catalogs: Mutex<ZdrCatalogs>,
}
impl Broker {
	pub fn new(
		config: Config,
		keys: PublicKeys,
		source: Arc<dyn KeyMaterialSource>,
		audit: Arc<dyn AuditSink>,
	) -> Result<Self, &'static str> {
		if config.requests_per_second <= 0.0
			|| config.issuer.is_empty()
			|| config.audience.is_empty()
			|| !config.requests_per_second.is_finite()
			// One media inference makes two discovery requests and one chat call.
			|| config.burst < 3
			|| config.inference_deadline.is_zero()
			|| config.inference_deadline > Duration::from_secs(3600)
			|| config.byok_project_number.is_empty()
			|| !config
				.byok_project_number
				.bytes()
				.all(|b| b.is_ascii_digit())
			|| !config.secret_prefix.starts_with("aidash-")
			|| !config.secret_prefix.ends_with("-cred-")
			|| !config
				.secret_prefix
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b == b'-')
		{
			return Err("invalid broker configuration");
		}
		let client = reqwest::Client::builder()
			.redirect(reqwest::redirect::Policy::none())
			.connect_timeout(Duration::from_secs(3))
			.timeout(config.inference_deadline)
			.build()
			.map_err(|_| "invalid broker HTTP client")?;
		Ok(Self {
			config,
			keys,
			source,
			audit,
			client,
			cache: Arc::default(),
			buckets: Mutex::default(),
			zdr_catalogs: Mutex::default(),
			catalog: HashMap::from([(
				"openrouter".into(),
				aidash_domain::provider_credentials::Provider::Openrouter
					.base_url()
					.into(),
			)]),
		})
	}
	pub fn router(self: Arc<Self>) -> Router {
		Router::new().fallback(relay).with_state(self)
	}
	/// The `data` array of OpenRouter's `/endpoints/zdr`, read with the
	/// Tenant's own key. `None` when it cannot be read; the call is refused.
	async fn zdr_catalog(
		&self,
		outside: &mut aidash_application::OutsideTx,
		root: &str,
		tenant: &str,
		key: &SecretString,
		deadline: Instant,
	) -> Option<Arc<Vec<Value>>> {
		let cache_key = (root.to_owned(), tenant.to_owned());
		if let Some((at, catalog)) = self
			.zdr_catalogs
			.lock()
			.expect("ZDR catalog lock")
			.get(&cache_key)
			&& at.elapsed() < ZDR_CATALOG_TTL
		{
			return Some(catalog.clone());
		}
		let body = outside
			.exclusive(async || {
				let response = tokio::time::timeout_at(
					deadline,
					self.client
						.get(format!("{root}/v1/endpoints/zdr"))
						.bearer_auth(key.expose_secret())
						.send(),
				)
				.await
				.ok()?
				.ok()?;
				if !response.status().is_success() {
					return None;
				}
				let mut body = Vec::new();
				let mut stream = response.bytes_stream();
				while let Ok(Some(chunk)) = tokio::time::timeout_at(deadline, stream.next()).await {
					let chunk = chunk.ok()?;
					if body.len().saturating_add(chunk.len()) > ZDR_CATALOG_LIMIT {
						return None;
					}
					body.extend_from_slice(&chunk);
				}
				Some(body)
			})
			.await?;
		let mut value: Value = serde_json::from_slice(&body).ok()?;
		let Value::Array(data) = value.get_mut("data")?.take() else {
			return None;
		};
		let catalog = Arc::new(data);
		let mut catalogs = self.zdr_catalogs.lock().expect("ZDR catalog lock");
		catalogs.retain(|_, (at, _)| at.elapsed() < ZDR_CATALOG_TTL);
		if catalogs.len() >= 128 {
			catalogs.clear();
		}
		catalogs.insert(cache_key, (Instant::now(), catalog.clone()));
		Some(catalog)
	}
	fn rate_limit(&self, credential: uuid::Uuid) -> bool {
		take_token(
			&self.buckets,
			credential,
			self.config.requests_per_second,
			self.config.burst,
		)
	}
	async fn key(&self, claims: &Claims) -> Result<SecretString, KeyMaterialError> {
		let secret = format!(
			"projects/{}/secrets/{}{}",
			self.config.byok_project_number, self.config.secret_prefix, claims.credential
		);
		let identity = (secret.clone(), claims.version.clone());
		{
			let mut cache = self.cache.lock().unwrap();
			cache.retain(|_, c| c.since.elapsed() < CACHE_TTL);
			if let Some(c) = cache.get(&identity) {
				return Ok(c.key.clone());
			}
		}
		let key = self.source.access(&secret, &claims.version).await?;
		let mut cache = self.cache.lock().unwrap();
		if cache.len() < 10000 {
			let since = Instant::now();
			cache.insert(
				identity.clone(),
				Cached {
					key: key.clone(),
					since,
				},
			);
			// Clear idle entries too. The timer retains neither the broker nor Key Material.
			let cache = Arc::downgrade(&self.cache);
			tokio::spawn(async move {
				tokio::time::sleep_until(since + CACHE_TTL).await;
				if let Some(cache) = cache.upgrade() {
					let mut cache = cache.lock().expect("Key Material cache lock");
					if cache
						.get(&identity)
						.is_some_and(|entry| entry.since == since)
					{
						cache.remove(&identity);
					}
				}
			});
		}
		Ok(key)
	}
}
fn failure(f: Failure) -> Response {
	let status = match f {
		Failure::InvalidSignature | Failure::UnknownKid | Failure::Expired | Failure::Audience => {
			StatusCode::UNAUTHORIZED
		}
		_ => StatusCode::FORBIDDEN,
	};
	(
		status,
		axum::Json(json!({"error":{"code":format!("capability_{f}")}})),
	)
		.into_response()
}
fn safe_error(status: StatusCode, reason: &str) -> Response {
	(status, axum::Json(json!({"error":{"message":reason}}))).into_response()
}
/// The operation, the upstream path relative to the API root (`…/api`), and
/// the request size limit.
fn route(request: &Request, claims: &Claims) -> Result<(Operation, String, usize), Failure> {
	let uri = request.uri();
	if uri.scheme().is_some() || uri.authority().is_some() || uri.query().is_some() {
		return Err(Failure::ClaimViolation);
	}
	// The Decisions API is the alpha endpoint beside `v1` (ADR 0066).
	if request.method() == axum::http::Method::POST && uri.path() == "/api/alpha/decisions" {
		if !claims.ops.contains(&Operation::Decision) {
			return Err(Failure::Operation);
		}
		return Ok((Operation::Decision, DECISIONS_PATH.into(), DECISION_LIMIT));
	}
	let path = uri
		.path()
		.strip_prefix("/api/v1/")
		.ok_or(Failure::Operation)?;
	if path.bytes().any(|b| b == b'%' || b == b'\\')
		|| path
			.split('/')
			.any(|s| s == "." || s == ".." || s.is_empty())
	{
		return Err(Failure::ClaimViolation);
	}
	let result = match (request.method().as_str(), path) {
		("POST", "chat/completions") => (Operation::Chat, 1024 * 1024),
		// OpenRouter's Responses API is the same inference authority as chat.
		("POST", "responses") => (Operation::Chat, 1024 * 1024),
		("POST", "embeddings") => (Operation::Embeddings, 1024 * 1024),
		// System One answers carry only probabilities and usage (ADR 0041).
		("POST", "systemone") => (Operation::Decision, DECISION_LIMIT),
		("GET", "endpoints/zdr") => (Operation::Discovery, 8 * 1024 * 1024),
		("GET", "models/user")
			if claims.ops == [Operation::Discovery]
				&& claims.max_output_tokens == 1
				&& matches!(
					claims.sub,
					aidash_capability::TokenSubject::Maintenance {
						maintenance: aidash_capability::Maintenance::MemoryRetention,
						..
					}
				) =>
		{
			(Operation::Discovery, MODEL_ACCESS_CATALOG_LIMIT)
		}
		("GET", p) if p.starts_with("models/") && p.ends_with("/endpoints") => {
			let model = p
				.strip_prefix("models/")
				.and_then(|path| path.strip_suffix("/endpoints"))
				.ok_or(Failure::Model)?;
			if aidash_domain::provider_credentials::validate_model_id(model).is_err()
				|| model != claims.model
			{
				return Err(Failure::Model);
			}
			(Operation::Discovery, 2 * 1024 * 1024)
		}
		_ => return Err(Failure::Operation),
	};
	if !claims.ops.contains(&result.0) {
		return Err(Failure::Operation);
	}
	Ok((result.0, format!("v1/{path}"), result.1))
}
const ZDR_CATALOG_TTL: Duration = Duration::from_secs(30);
const ZDR_CATALOG_LIMIT: usize = 8 * 1024 * 1024;
/// A strict zero data retention body must pin `provider.only` to routes the
/// current ZDR catalog does not mark as Safety Retention (#961, #963).
fn strict_zdr_only(body: &[u8], claims: &Claims, catalog: &[Value]) -> Result<(), Failure> {
	let value = policy::parse(body)?;
	if aidash_domain::data_protection::only_meets(
		value.pointer("/provider/only"),
		catalog,
		&claims.model,
		Requirement::Zdr,
	) {
		Ok(())
	} else {
		Err(Failure::ClaimViolation)
	}
}
/// The Decisions API's path under the API root.
const DECISIONS_PATH: &str = "alpha/decisions";
/// OpenRouter's Responses API under the API root.
const RESPONSES_PATH: &str = "v1/responses";
fn signed_requirement(claims: &Claims) -> Requirement {
	match claims.data_protection {
		DataProtectionRequirement::Zdr => Requirement::Zdr,
		DataProtectionRequirement::SafetyRetention => Requirement::SafetyRetention,
		DataProtectionRequirement::NoTraining => Requirement::NoTraining,
		DataProtectionRequirement::None => Requirement::None,
	}
}
fn body_policy(body: &[u8], claims: &Claims, op: Operation, path: &str) -> Result<(), Failure> {
	if op == Operation::Discovery {
		return if body.is_empty() {
			Ok(())
		} else {
			Err(Failure::ClaimViolation)
		};
	}
	let value = policy::parse(body)?;
	let responses = path == RESPONSES_PATH;
	// A capability authorizes one model; OpenRouter's models adds fallback models.
	if value.get("model").and_then(Value::as_str) != Some(&claims.model)
		|| value.get("models").is_some()
	{
		return Err(Failure::Model);
	}
	if op == Operation::Embeddings {
		policy::embedding_input(value.get("input"))?;
		if value.get("input").is_some_and(Value::is_string) && body.len() > REQUEST_LIMIT {
			return Err(Failure::ClaimViolation);
		}
	}
	// Premium aliases are outside the signed inference authority on every API.
	if value.get("speed").is_some()
		|| value
			.get("service_tier")
			.is_some_and(|tier| tier.as_str() != Some("default"))
	{
		return Err(Failure::ClaimViolation);
	}
	if op == Operation::Chat && responses {
		// Responses has one completion limit and no alternate names.
		if value.get("max_tokens").is_some()
			|| value.get("max_completion_tokens").is_some()
			|| value
				.get("max_output_tokens")
				.and_then(Value::as_u64)
				.is_none_or(|max| max == 0 || max > claims.max_output_tokens)
		{
			return Err(Failure::ClaimViolation);
		}
	} else if op == Operation::Chat
		// Keep one completion limit; the provider also accepts an alternate name.
		&& (value.get("max_completion_tokens").is_some()
			|| value
				.get("max_tokens")
				.and_then(Value::as_u64)
				.is_none_or(|max| max == 0 || max > claims.max_output_tokens))
	{
		return Err(Failure::ClaimViolation);
	}
	if op == Operation::Chat {
		if !claims.provider_tools.is_empty()
			&& !matches!(claims.sub, aidash_capability::TokenSubject::Run { .. })
		{
			return Err(Failure::ClaimViolation);
		}
		if !responses
			&& value["tools"].as_array().into_iter().flatten().any(|tool| {
				tool["type"]
					.as_str()
					.and_then(aidash_domain::tool::provider_tools::declaration)
					.is_some_and(|d| d.requires_responses)
			}) {
			return Err(Failure::ClaimViolation);
		}
		aidash_domain::tool::provider_tools::authorize(
			&value,
			claims.provider_tools.iter().map(|tool| {
				(
					tool.tool_type.as_str(),
					tool.parameters_digest.as_str(),
					tool.max_tool_calls,
				)
			}),
		)
		.map_err(|_| Failure::ClaimViolation)?;
	}
	if op == Operation::Chat && responses {
		// The signed completion-token bound authorizes text output only. The
		// proxy stores nothing, so stateful and stored-prompt controls are
		// outside the signed authority.
		if value
			.get("modalities")
			.is_some_and(|modalities| modalities != &json!(["text"]))
			|| value.get("image_config").is_some()
			|| value.get("audio").is_some()
			|| value
				.get("store")
				.is_some_and(|store| store != &Value::Bool(false))
			|| value
				.get("previous_response_id")
				.is_some_and(|value| !value.is_null())
			|| value
				.get("background")
				.is_some_and(|value| value != &Value::Bool(false))
			|| value.get("prompt").is_some()
		{
			return Err(Failure::ClaimViolation);
		}
	} else if op == Operation::Chat
		// The signed completion-token bound authorizes text output only.
		&& (value
			.get("modalities")
			.is_some_and(|modalities| modalities != &json!(["text"]))
			|| value.get("image_config").is_some()
			|| value.get("audio").is_some())
	{
		return Err(Failure::ClaimViolation);
	}
	if !match claims.data_protection {
		DataProtectionRequirement::Zdr | DataProtectionRequirement::SafetyRetention => {
			value.pointer("/provider/zdr") == Some(&Value::Bool(true))
		}
		DataProtectionRequirement::NoTraining => {
			value.pointer("/provider/zdr") == Some(&Value::Bool(true))
				|| value
					.pointer("/provider/data_collection")
					.and_then(Value::as_str)
					== Some("deny")
		}
		DataProtectionRequirement::None => true,
	} {
		return Err(Failure::ClaimViolation);
	}
	if op == Operation::Chat
		&& value.pointer("/provider/require_parameters") != Some(&Value::Bool(true))
	{
		return Err(Failure::ClaimViolation);
	}
	if op == Operation::Chat {
		if responses {
			// authorize() already tied the shell entry, container id included, to the signed digest.
			let container = value["tools"]
				.as_array()
				.into_iter()
				.flatten()
				.find(|tool| tool["type"] == "openrouter:shell")
				.and_then(|tool| tool["parameters"]["environment"]["container_id"].as_str());
			policy::responses_input(&value, claims.cache_breakpoints, container)?;
		} else {
			policy::chat_input(&value, claims.cache_breakpoints)?;
		}
	}
	if op == Operation::Decision {
		policy::decision_input(
			&value,
			path == DECISIONS_PATH,
			&claims.hosts,
			signed_requirement(claims),
		)?;
	}
	Ok(())
}
fn audit(
	claims: &Claims,
	op: Operation,
	status: StatusCode,
	start: Instant,
	usage: Option<Value>,
) -> Audit {
	Audit {
		jti: claims.jti,
		subject: claims.sub.clone(),
		tenant: claims.tenant.clone(),
		credential: claims.credential,
		version: claims.version.clone(),
		provider: claims.provider.clone(),
		model: claims.model.clone(),
		operation: op,
		status: status.as_u16(),
		latency_ms: start.elapsed().as_millis(),
		usage,
	}
}
/// Copy only numeric token usage, never arbitrary upstream fields into logs.
fn usage(value: &Value) -> Option<Value> {
	// Chat Completions reports usage at the top level; a Responses terminal
	// event carries it inside `response`.
	let v = value
		.get("usage")
		.or_else(|| value.pointer("/response/usage"))?;
	let mut clean = serde_json::Map::new();
	for field in [
		"prompt_tokens",
		"completion_tokens",
		"total_tokens",
		// System One reports input and output tokens instead.
		"input_tokens",
		"output_tokens",
	] {
		if let Some(count) = v.get(field).and_then(Value::as_u64) {
			clean.insert(field.into(), json!(count));
		}
	}
	// OpenRouter's reported USD cost; it is a number, never provider text.
	if let Some(cost) = v
		.get("cost")
		.and_then(Value::as_f64)
		.filter(|cost| cost.is_finite() && *cost >= 0.0)
	{
		clean.insert("cost".into(), json!(cost));
	}
	if clean.is_empty() {
		None
	} else {
		Some(Value::Object(clean))
	}
}
// Drop also records disconnects; the stream owns this guard after headers are sent.
struct AuditGuard {
	started: Instant,
	sink: Arc<dyn AuditSink>,
	entry: Audit,
}
impl Drop for AuditGuard {
	fn drop(&mut self) {
		self.entry.latency_ms = self.started.elapsed().as_millis();
		self.sink.record(&self.entry);
	}
}
impl AuditGuard {
	fn status(&mut self, status: StatusCode) {
		self.entry.status = status.as_u16();
	}
	fn failure(&mut self, value: Failure) -> Response {
		let response = failure(value);
		self.status(response.status());
		response
	}
	fn error(&mut self, status: StatusCode, reason: &str) -> Response {
		self.status(status);
		safe_error(status, reason)
	}
}

fn no_database(_: &'static str) {}

/// Execute one stateless broker relay request inside an owner-scoped
/// [`aidash_application::OutsideTx`] root (ADR 0234). `aidash-broker` holds
/// no database pool; Axum response body streaming outlives the handler future.
pub(crate) async fn broker_root<T>(
	work: impl for<'a> AsyncFnOnce(&'a mut aidash_application::OutsideTx) -> T,
) -> T {
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		no_database,
		work,
	))
	.await
}

async fn selected_catalog_model(
	mut response: reqwest::Response,
	model: &str,
	deadline: Instant,
) -> Option<Value> {
	let mut body = Vec::new();
	while let Some(chunk) = tokio::time::timeout_at(deadline, response.chunk())
		.await
		.ok()?
		.ok()?
	{
		if body.len().saturating_add(chunk.len()) > MODEL_ACCESS_CATALOG_LIMIT {
			return None;
		}
		body.extend_from_slice(&chunk);
	}
	let catalog: Value = serde_json::from_slice(&body).ok()?;
	let selected: Vec<_> = catalog["data"]
		.as_array()?
		.iter()
		.find(|entry| entry["id"].as_str() == Some(model))
		.map(|entry| json!({"id":model,"supported_parameters":entry["supported_parameters"]}))
		.into_iter()
		.collect();
	Some(json!({"data":selected}))
}

async fn relay(State(broker): State<Arc<Broker>>, request: Request) -> Response {
	let now = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs();
	let Some(token) = request
		.headers()
		.get(header::AUTHORIZATION)
		.and_then(|v| v.to_str().ok())
		.and_then(|v| v.strip_prefix("Bearer "))
	else {
		return failure(Failure::InvalidSignature);
	};
	let claims =
		match broker
			.keys
			.verify(token, &broker.config.issuer, &broker.config.audience, now)
		{
			Ok(c) => c,
			Err(e) => return failure(e),
		};
	let (op, path, limit) = match route(&request, &claims) {
		Ok(r) => r,
		Err(e) => return failure(e),
	};
	let Some(base) = broker.catalog.get(&claims.provider) else {
		return failure(Failure::Tenant);
	};
	let start = Instant::now();
	let deadline = start + broker.config.inference_deadline;
	let mut guard = AuditGuard {
		started: start,
		sink: broker.audit.clone(),
		entry: audit(&claims, op, StatusCode::from_u16(499).unwrap(), start, None),
	};
	if !broker.rate_limit(claims.credential) {
		return guard.error(
			StatusCode::TOO_MANY_REQUESTS,
			"Provider Credential rate limit exceeded",
		);
	}
	let method = request.method().clone();
	let request_limit = match op {
		Operation::Chat | Operation::Embeddings => CHAT_REQUEST_LIMIT,
		Operation::Decision => DECISION_LIMIT,
		_ => REQUEST_LIMIT,
	};
	let body = match tokio::time::timeout_at(deadline, to_bytes(request.into_body(), request_limit))
		.await
	{
		Ok(Ok(b)) => b,
		Ok(Err(_)) => return guard.failure(Failure::ClaimViolation),
		Err(_) => return guard.error(StatusCode::REQUEST_TIMEOUT, "request admission timed out"),
	};
	if let Err(e) = body_policy(&body, &claims, op, &path) {
		return guard.failure(e);
	}
	let key = match tokio::time::timeout_at(deadline, broker.key(&claims)).await {
		Ok(Ok(k)) => k,
		Ok(Err(KeyMaterialError::Unavailable)) => return guard.failure(Failure::Credential),
		_ => {
			return guard.error(StatusCode::SERVICE_UNAVAILABLE, "Secret Store unavailable");
		}
	};
	// Only the code-defined Provider Catalog chooses the base, never inbound headers/URLs.
	let Some(root) = base.trim_end_matches('/').strip_suffix("/v1") else {
		return guard.failure(Failure::Tenant);
	};
	// Stateless broker root: `aidash-broker` holds no database pool. The ZDR
	// catalog fetch and upstream header wait run under `outside.exclusive`.
	let (upstream, catalog_reply) = match broker_root(async |outside| {
		if claims.data_protection == DataProtectionRequirement::Zdr
			&& matches!(
				op,
				Operation::Chat | Operation::Embeddings | Operation::Decision
			) {
			let Some(catalog) = broker
				.zdr_catalog(outside, root, &claims.tenant, &key, deadline)
				.await
			else {
				return Err(guard.error(
					StatusCode::SERVICE_UNAVAILABLE,
					"Zero Data Retention catalog unavailable",
				));
			};
			if let Err(e) = strict_zdr_only(&body, &claims, &catalog) {
				return Err(guard.failure(e));
			}
		}
		let call = broker
			.client
			.request(method, format!("{root}/{path}"))
			.bearer_auth(key.expose_secret())
			.header(header::CONTENT_TYPE, "application/json")
			.body(body);
		let upstream = match outside
			.exclusive(async || tokio::time::timeout_at(deadline, call.send()).await)
			.await
		{
			Ok(Ok(r)) => r,
			_ => return Err(guard.error(StatusCode::BAD_GATEWAY, "provider unavailable")),
		};
		let status = upstream.status();
		if !status.is_success() {
			let detail = outside
				.exclusive(async || {
					let mut stream = upstream.bytes_stream();
					let mut detail = zeroize::Zeroizing::new(Vec::new());
					while let Ok(Some(Ok(chunk))) =
						tokio::time::timeout_at(deadline, stream.next()).await
					{
						if detail.len().saturating_add(chunk.len()) > ERROR_LIMIT {
							break;
						}
						detail.extend_from_slice(&chunk);
					}
					detail
				})
				.await;
			let audio_limit = serde_json::from_slice::<Value>(&detail)
				.ok()
				.and_then(|v| {
					v.pointer("/error/message")
						.and_then(Value::as_str)
						.map(str::to_ascii_lowercase)
				})
				.is_some_and(|v| {
					v.contains("audio")
						&& (v.contains("exceed")
							|| v.contains("too long")
							|| v.contains("duration limit"))
				});
			return Err(guard.error(
				status,
				if audio_limit {
					"Audio exceeds the provider limit"
				} else {
					"upstream rejected the request"
				},
			));
		}
		if path == MODEL_ACCESS_CATALOG_PATH {
			let catalog = outside
				.exclusive(async || selected_catalog_model(upstream, &claims.model, deadline).await)
				.await;
			let Some(catalog) = catalog else {
				return Err(guard.error(
					StatusCode::BAD_GATEWAY,
					"provider model catalog unavailable",
				));
			};
			return Ok((None, Some((status, catalog))));
		}
		Ok((Some(upstream), None))
	})
	.await
	{
		Ok(result) => result,
		Err(response) => return response,
	};
	if let Some((status, catalog)) = catalog_reply {
		guard.status(status);
		return (
			status,
			[(header::CACHE_CONTROL, "no-store")],
			axum::Json(catalog),
		)
			.into_response();
	}
	let upstream = upstream.expect("non-catalog relay returns upstream response");
	let status = upstream.status();
	let sse = upstream
		.headers()
		.get(header::CONTENT_TYPE)
		.and_then(|v| v.to_str().ok())
		.is_some_and(|v| v.starts_with("text/event-stream"));
	let output: std::pin::Pin<
		Box<dyn futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send>,
	> = Box::pin(async_stream::try_stream! {
		let mut stream = upstream.bytes_stream(); let mut total = 0usize; let mut pending = Vec::new();
		let mut completed = true;
		loop {
			let next = match tokio::time::timeout_at(deadline, stream.next()).await { Ok(v) => v, Err(_) => { completed = false; break; } };
			let Some(chunk) = next else { break; };
			let chunk = match chunk { Ok(c) => c, Err(_) => { completed = false; break; } };
			total = total.saturating_add(chunk.len()); if total > limit { completed = false; break; }
			if sse {
				// Keep at most one bounded SSE line; streamed bodies never accumulate.
				for byte in &chunk {
					if *byte == b'\n' {
						if let Some(data) = pending.strip_prefix(b"data:") && let Ok(value) = serde_json::from_slice::<Value>(data)
							&& let Some(u) = usage(&value) { guard.entry.usage = Some(u); }
						pending.clear();
					} else if pending.len() <= ERROR_LIMIT { pending.push(*byte); }
				}
			} else { pending.extend_from_slice(&chunk); }
			yield chunk;
		}
		if !sse && let Ok(value) = serde_json::from_slice::<Value>(&pending) { guard.entry.usage = usage(&value); }
		guard.status(if completed { status } else { StatusCode::BAD_GATEWAY });
		if !completed { Err(std::io::Error::other("provider response unavailable or limit exceeded"))?; }
	});
	Response::builder()
		.status(status)
		.header(
			header::CONTENT_TYPE,
			if sse {
				"text/event-stream"
			} else {
				"application/json"
			},
		)
		.header(header::CACHE_CONTROL, "no-store")
		.body(Body::from_stream(output))
		.unwrap()
}

#[cfg(test)]
mod tests;
