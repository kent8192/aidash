//! Model access of External Agents (ADR 0291). A harness sends its model requests to
//! `/v3/external-agent-gateway/{provider}/{operation}/…` with the token of its one
//! operation. The gateway puts the Tenant's API key in the token's place, settles
//! what the request used, and cuts the answer once the Run may no longer act.

use super::*;
use aidash_capability::workspace_secret::Attach;
use aidash_domain::{
	ExecutionGeneration, RunAuthority, TenantId,
	external_agent::{CLAUDE_API_ORIGIN, GATEWAY_HEADER, GATEWAY_PATH_PREFIX, Harness},
	ids::{AttemptId, OperationId},
	keyless::Destination,
	provider::usage::UsageOutcome,
	provider_credentials::Provider,
};
use hyper::HeaderMap;
use std::sync::Mutex;
use uuid::Uuid;

mod usage;
use usage::UsageReader;

/// How long a model may stay silent. It can think for minutes before its first or
/// its next event, and every harness has a limit of its own.
pub(super) const SILENCE: Duration = Duration::from_secs(300);
/// Where a Google client puts its API key.
const GOOGLE_KEY: &str = "x-goog-api-key";
/// Beta flag required by Anthropic for OAuth Bearer subscription inference.
const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";

pub(super) const FORBIDDEN: Refusal = Refusal {
	status: StatusCode::FORBIDDEN,
	code: "gateway_forbidden",
};
const NO_ROUTE: Refusal = Refusal {
	status: StatusCode::NOT_FOUND,
	code: "egress_route_not_found",
};
const NO_SECRET: Refusal = Refusal {
	status: StatusCode::FAILED_DEPENDENCY,
	code: "secret_unavailable",
};

/// The model API that a harness speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModelApi {
	Anthropic,
	OpenAi,
	Google,
}

impl From<Harness> for ModelApi {
	fn from(harness: Harness) -> Self {
		match harness {
			Harness::ClaudeCode => Self::Anthropic,
			Harness::Codex => Self::OpenAi,
			Harness::Antigravity => Self::Google,
		}
	}
}

impl ModelApi {
	/// The API that `provider` keeps for its own models.
	pub fn of(provider: Provider) -> Option<Self> {
		match provider {
			Provider::Anthropic => Some(Self::Anthropic),
			Provider::Openai => Some(Self::OpenAi),
			Provider::Google => Some(Self::Google),
			_ => None,
		}
	}

	/// The `{provider}` of the gateway route.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Anthropic => "anthropic",
			Self::OpenAi => "openai",
			Self::Google => "google",
		}
	}

	pub fn parse(provider: &str) -> Option<Self> {
		match provider {
			"anthropic" => Some(Self::Anthropic),
			"openai" => Some(Self::OpenAi),
			"google" | "gemini" => Some(Self::Google),
			_ => None,
		}
	}

	pub const fn origin(self) -> &'static str {
		match self {
			Self::Anthropic => CLAUDE_API_ORIGIN,
			Self::OpenAi => "https://api.openai.com",
			Self::Google => "https://generativelanguage.googleapis.com",
		}
	}

	/// How the API takes its key.
	pub fn attach(self) -> Attach {
		match self {
			Self::Anthropic => Attach::Header {
				name: "x-api-key".into(),
			},
			Self::OpenAi => Attach::Bearer,
			Self::Google => Attach::Header {
				name: GOOGLE_KEY.into(),
			},
		}
	}

	/// The base URL to give the harness of `operation`. Claude Code appends
	/// `/v1/messages` to it, Codex `/responses` and Antigravity `/v1beta/models/…`.
	pub fn base_url(self, gateway: &str, operation: OperationId) -> String {
		let gateway = gateway.trim_end_matches('/');
		let version = if self == Self::OpenAi { "/v1" } else { "" };
		format!(
			"{gateway}{GATEWAY_PATH_PREFIX}{}/{operation}{version}",
			self.as_str()
		)
	}

	/// The provider's URL for what a harness asked below its base URL.
	pub fn target(self, path: &str, query: Option<&str>) -> crate::Result<Url> {
		let invalid = || crate::Error::Invalid("invalid_egress_route".into());
		if path.is_empty()
			|| path.contains('\\')
			|| path.chars().any(char::is_control)
			|| path.split('/').any(|segment| segment == "..")
		{
			return Err(invalid());
		}
		let base = Url::parse(self.origin()).map_err(|_| invalid())?;
		let mut url = base
			.join(path.trim_start_matches('/'))
			.map_err(|_| invalid())?;
		if url.origin() != base.origin() || !url.username().is_empty() || url.password().is_some() {
			return Err(invalid());
		}
		// Google also takes an API key in the query. This one can only be the token.
		let kept = |pair: &&str| self != Self::Google || !pair.starts_with("key=");
		let query: Vec<_> = query.unwrap_or_default().split('&').filter(kept).collect();
		url.set_fragment(None);
		url.set_query(
			Some(&query.join("&"))
				.filter(|query| !query.is_empty())
				.map(|query| query.as_str()),
		);
		Ok(url)
	}

	/// What `method` on the provider's `path` asks. Nothing else gets the key: the
	/// gateway could not tell what it cost.
	fn call(self, method: &hyper::Method, path: &str) -> Option<ModelCall> {
		let inference = || Some(ModelCall::Inference(Uuid::new_v4().into()));
		let path: Vec<_> = path.trim_start_matches('/').split('/').collect();
		match (self, method.as_str(), path.as_slice()) {
			(Self::Anthropic, "POST", ["v1", "messages"])
			| (Self::OpenAi, "POST", ["v1", "responses"]) => inference(),
			(Self::Anthropic, "POST", ["v1", "messages", "count_tokens"]) => {
				Some(ModelCall::Lookup)
			}
			(Self::Google, "POST", ["v1" | "v1beta", "models", model]) => {
				match model.rsplit_once(':')?.1 {
					"generateContent" | "streamGenerateContent" => inference(),
					"countTokens" => Some(ModelCall::Lookup),
					_ => None,
				}
			}
			(_, "GET", ["v1" | "v1beta", "models"] | ["v1" | "v1beta", "models", _]) => {
				Some(ModelCall::Lookup)
			}
			_ => None,
		}
	}

	/// The operation's token, from its own header or from where the harness puts
	/// an API key.
	fn token(self, headers: &HeaderMap) -> Option<String> {
		fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
			headers.get(name)?.to_str().ok()
		}
		text(headers, GATEWAY_HEADER)
			.or_else(|| match self.attach() {
				Attach::Bearer => text(headers, "authorization")?.strip_prefix("Bearer "),
				Attach::Basic { .. } => text(headers, "authorization")?.strip_prefix("Basic "),
				Attach::Header { name } => text(headers, &name),
			})
			.map(str::trim)
			.filter(|token| !token.is_empty() && token.len() <= 2048)
			.map(str::to_owned)
	}
}

/// What a harness may ask of its model API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelCall {
	/// One inference. The provider charges for it, and its answer tells what it used.
	Inference(AttemptId),
	/// A free question, such as which models there are.
	Lookup,
}

/// One admitted model request. The gateway keeps the original generation for as
/// long as the answer streams.
pub struct ExternalAgentGatewayAdmission {
	pub authority: RunAuthority,
	/// Whose key pays, which is the Tenant of the Run's Workspace.
	pub tenant_id: TenantId,
	pub destination: Destination,
	pub expires_at: chrono::DateTime<chrono::Utc>,
	pub credential: Option<secrecy::SecretString>,
	pub attach: Attach,
	pub route: Option<aidash_application::workspace_secrets::SecretRoute>,
	pub is_subscription: bool,
	/// Server-held subscription credential generation injected for this request, when applicable
	/// (ADR 0295 M-R2-07).
	pub subscription_generation: Option<i64>,
}

#[async_trait::async_trait]
pub trait ExternalAgentAuthority: Send + Sync {
	/// Admits one request. An inference reserves what it can cost under its attempt.
	/// A lookup takes no money, and is no dispatch of a `GoalJudge` either.
	async fn admit_external_agent_gateway(
		&self,
		operation_id: OperationId,
		api: ModelApi,
		token: &str,
		call: ModelCall,
	) -> crate::Result<ExternalAgentGatewayAdmission>;
	async fn external_agent_gateway_active(
		&self,
		operation_id: OperationId,
		authority: &RunAuthority,
	) -> crate::Result<()>;
	/// Settles an admitted inference, whether or not it was sent and answered. The
	/// gateway repeats the call after an error, so it can arrive twice.
	async fn settle_external_agent_gateway(
		&self,
		operation_id: OperationId,
		authority: &RunAuthority,
		attempt: AttemptId,
		outcome: &UsageOutcome,
	) -> crate::Result<()>;
	/// Report that upstream returned HTTP 401 for the specific subscription credential
	/// `generation` injected on this request (ADR 0295 M-R2-07).
	async fn report_subscription_auth_rejected(
		&self,
		_operation_id: OperationId,
		_authority: &RunAuthority,
		_generation: i64,
	) -> crate::Result<()> {
		Ok(())
	}
}

enum Usage {
	Known(UsageOutcome),
	/// The answer tells it while it passes.
	Reading(UsageReader),
}

/// The [`Meter`] of a model request. Its record is what the provider charges for,
/// which is tokens and not bytes.
pub(super) struct ModelUsage {
	authority: Arc<dyn ExternalAgentAuthority>,
	api: ModelApi,
	operation: OperationId,
	run: RunAuthority,
	call: ModelCall,
	subscription_generation: Option<i64>,
	reported_rejection: std::sync::atomic::AtomicBool,
	usage: Mutex<Usage>,
}

impl ModelUsage {
	/// What logs call the destination.
	pub(super) fn service(&self) -> String {
		format!("external_agent_gateway/{}", self.api.as_str())
	}

	pub(super) fn set(&self, outcome: UsageOutcome) {
		*self.usage.lock().unwrap() = Usage::Known(outcome);
	}

	/// Persist the rejected subscription credential generation BEFORE forwarding HTTP 401 to the
	/// harness so `/complete` can never race ahead of rejection tracking (ADR 0295 M-R3-04).
	pub(super) async fn record_auth_rejected(&self) -> crate::Result<()> {
		let Some(generation) = self.subscription_generation else {
			return Ok(());
		};
		if self
			.reported_rejection
			.load(std::sync::atomic::Ordering::Acquire)
		{
			return Ok(());
		}
		let mut last_err = None;
		for attempt in 0..3 {
			match self
				.authority
				.report_subscription_auth_rejected(self.operation, &self.run, generation)
				.await
			{
				Ok(()) => {
					self.reported_rejection
						.store(true, std::sync::atomic::Ordering::Release);
					return Ok(());
				}
				Err(error) => {
					last_err = Some(error);
					if attempt < 2 {
						tokio::time::sleep(Duration::from_millis(25)).await;
					}
				}
			}
		}
		Err(last_err.expect("loop ran"))
	}

	/// Takes the head of the provider's answer.
	pub(super) fn answered(&self, status: StatusCode, headers: &HeaderMap) {
		*self.usage.lock().unwrap() = if status.is_success() {
			Usage::Reading(UsageReader::new(self.api, headers))
		} else {
			Usage::Known(UsageOutcome::Rejected {
				class: "provider_refused".into(),
			})
		};
	}

	/// Takes the next bytes of the answer's body, or its end.
	pub(super) fn read(&self, bytes: Option<&[u8]>) {
		if let Usage::Reading(answer) = &mut *self.usage.lock().unwrap() {
			match bytes {
				Some(bytes) => answer.read(bytes),
				None => answer.end(),
			}
		}
	}
}

#[async_trait::async_trait]
impl Meter for ModelUsage {
	async fn check_active(&self) -> crate::Result<()> {
		self.authority
			.external_agent_gateway_active(self.operation, &self.run)
			.await
	}

	async fn charge(&self, _: Direction, _: usize) -> crate::Result<()> {
		Ok(())
	}

	async fn finish(&self, status: u16, _: RequestTimes, _: Option<&str>) -> crate::Result<()> {
		if status == StatusCode::UNAUTHORIZED.as_u16()
			&& let Err(error) = self.record_auth_rejected().await
		{
			tracing::warn!(
				operation = %self.operation,
				generation = ?self.subscription_generation,
				%error,
				"Could not record rejected subscription credential generation"
			);
		}
		let ModelCall::Inference(attempt) = self.call else {
			return Ok(());
		};
		let outcome = match &*self.usage.lock().unwrap() {
			Usage::Known(outcome) => outcome.clone(),
			Usage::Reading(answer) => answer.outcome(),
		};
		let operation = self.operation;
		self.authority
			.settle_external_agent_gateway(operation, &self.run, attempt, &outcome)
			.await
			.map_err(|error| {
				crate::Error::Unavailable(format!(
					"{} usage of attempt {attempt} in operation {operation}: {error}",
					outcome.as_str()
				))
			})
	}
}

pub(super) struct Admitted {
	target: Url,
	token: String,
	pub(super) admission: ExternalAgentGatewayAdmission,
	pub(super) usage: Arc<ModelUsage>,
}

pub(super) async fn admit(
	head: &hyper::http::request::Parts,
	settings: &GatewaySettings,
) -> Result<Admitted, Refusal> {
	let mut route = head
		.uri
		.path()
		.strip_prefix(GATEWAY_PATH_PREFIX)
		.unwrap_or_default()
		.splitn(3, '/');
	let (Some(api), Some(operation), Some(path)) = (
		route.next().and_then(ModelApi::parse),
		route.next().and_then(|id| id.parse::<OperationId>().ok()),
		route.next(),
	) else {
		return Err(NO_ROUTE);
	};
	let target = api.target(path, head.uri.query()).map_err(|_| Refusal {
		status: StatusCode::BAD_REQUEST,
		code: "invalid_egress_route",
	})?;
	let token = api.token(&head.headers).ok_or(Refusal {
		status: StatusCode::UNAUTHORIZED,
		code: "gateway_token_required",
	})?;
	let call = api.call(&head.method, target.path()).ok_or(NO_ROUTE)?;
	let authority = settings.agents.clone().ok_or(FORBIDDEN)?;
	let admission = authority
		.admit_external_agent_gateway(operation, api, &token, call)
		.await
		.map_err(|error| refused(error, operation, &token, target.path()))?;
	let usage = ModelUsage {
		authority,
		api,
		operation,
		run: admission.authority,
		call,
		subscription_generation: admission.subscription_generation,
		reported_rejection: std::sync::atomic::AtomicBool::new(false),
		usage: Mutex::new(Usage::Known(UsageOutcome::not_dispatched())),
	};
	Ok(Admitted {
		target,
		token,
		admission,
		usage: Arc::new(usage),
	})
}

/// What a harness learns of a failed admission. The cause stays in the log,
/// without what the request itself carried.
fn refused(error: crate::Error, operation: OperationId, token: &str, path: &str) -> Refusal {
	use crate::Error;
	match error {
		Error::Unauthorized => Refusal {
			status: StatusCode::UNAUTHORIZED,
			code: "gateway_token_invalid",
		},
		Error::ForbiddenBecause(_) => FORBIDDEN,
		Error::Invalid(message) if message == NO_SECRET.code => NO_SECRET,
		Error::Invalid(_) | Error::Upstream(_) | Error::Internal(_) | Error::Unavailable(_) => {
			Refusal {
				status: StatusCode::SERVICE_UNAVAILABLE,
				code: "broker_unavailable",
			}
		}
		error => {
			let cause = without(without(error.to_string(), token, "[token]"), path, "[path]");
			tracing::error!(%operation, %cause, "External agent gateway admission failed");
			Refusal::UNAVAILABLE
		}
	}
}

/// Who adds the key to a request.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyHolder {
	Gateway,
	Broker,
	Server,
}

/// The request as it leaves the gateway, without its body.
pub(super) async fn outgoing(
	head: &hyper::http::request::Parts,
	call: &Admitted,
	clients: &Clients,
	settings: &GatewaySettings,
) -> Result<(reqwest::RequestBuilder, KeyHolder), Refusal> {
	let (admission, usage) = (&call.admission, &call.usage);
	let workspace = &admission.authority.workspace_id;
	if admission.authority.generation == ExecutionGeneration::FIRST
		|| !aidash_domain::workspace_secrets::header_valid(admission.attach.header())
		|| (admission.route.is_some() && admission.credential.is_some())
		|| admission
			.route
			.as_ref()
			.is_some_and(|route| route.tenant_id != admission.tenant_id)
	{
		return Err(FORBIDDEN);
	}
	if !settings.accepts_tenant(&admission.tenant_id, workspace) {
		return Err(Refusal {
			status: StatusCode::FORBIDDEN,
			code: "egress_wrong_ip_group",
		});
	}
	let client = clients.reaching(admission.destination).ok_or(FORBIDDEN)?;
	let mut headers = attachment::filtered(&head.headers, admission.attach.header());
	// The usage is read from the answer, so the provider must not compress it.
	// Always strip every client-supplied auth/gateway header before attaching the real credential.
	for name in [
		GOOGLE_KEY,
		"accept-encoding",
		"x-api-key",
		"authorization",
		GATEWAY_HEADER,
	] {
		headers.remove(name);
	}
	if usage.api == ModelApi::Anthropic && admission.is_subscription {
		let mut betas: Vec<String> = headers
			.get_all("anthropic-beta")
			.iter()
			.filter_map(|v| v.to_str().ok())
			.flat_map(|v| v.split(','))
			.map(str::trim)
			.filter(|v| !v.is_empty())
			.map(str::to_owned)
			.collect();
		if !betas.iter().any(|b| b == ANTHROPIC_OAUTH_BETA) {
			betas.push(ANTHROPIC_OAUTH_BETA.to_owned());
		}
		headers.remove("anthropic-beta");
		if let Ok(value) = hyper::header::HeaderValue::from_str(&betas.join(",")) {
			headers.insert("anthropic-beta", value);
		}
	}
	let attacher = match (&admission.route, &admission.credential) {
		(Some(route), _) => attachment::Attacher::Broker(route),
		(None, None) => attachment::Attacher::Server {
			address: &settings.attacher,
			path: format!(
				"agents/{}/{}{}",
				usage.api.as_str(),
				usage.operation,
				call.target.path()
			),
			proof: &call.token,
		},
		(None, Some(key)) => {
			let request = client
				.request(head.method.clone(), call.target.clone())
				.headers(headers);
			let request = match &admission.attach {
				Attach::Bearer => request.bearer_auth(key.expose_secret()),
				Attach::Basic { username } => {
					request.basic_auth(username, Some(key.expose_secret()))
				}
				Attach::Header { name } => {
					let key = attachment::sensitive(key.expose_secret()).map_err(|_| NO_SECRET)?;
					request.header(name, key)
				}
			};
			return Ok((request, KeyHolder::Gateway));
		}
	};
	let hop = attacher
		.hop(&clients.permitted, &call.target, usage.api.origin())
		.await?;
	let request = hop
		.client
		.request(head.method.clone(), hop.target)
		.headers(headers)
		.header(SECRET_CALL, hop.proof);
	let holder = if hop.server {
		KeyHolder::Server
	} else {
		KeyHolder::Broker
	};
	Ok((request, holder))
}

#[cfg(test)]
mod tests;
