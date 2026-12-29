//! A Connection operation spends its dispatch at Egress. No response, including
//! a rejected session, can cause a second attempt inside this adapter.
use super::{HttpTools, TOOL_TIMEOUT, broker, tool_destination};
use crate::egress::{self, Label, Settled, Settling};
use aidash_application::{
	OutsideTx,
	egress::{Admission, Direction, ExternalAdmission, Meter, RequestTimes, ScopeAuthority},
	external_operations::{OperationTransport, TransportOutcome as Observation, TransportReport},
};
use aidash_domain::{
	ExactCall, agent_result::outside_body, egress::Authentication,
	external_operations::DispatchPermit, keyless::Destination, tool::ToolConfig,
};
use async_trait::async_trait;
use chrono::Utc;
use reqwest::{RequestBuilder, Response, Url};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::{
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

mod rpc;
#[cfg(test)]
mod tests;

/// The host resolves the registered service and tool configuration for this
/// exact call. The only arguments sent are those in the committed permit.
pub struct WorkspaceTools {
	pub tools: HttpTools,
	pub authority: Arc<dyn ScopeAuthority>,
	pub credential: SecretString,
	pub service: String,
	pub expected: ExactCall,
	pub configuration: ToolConfig,
}

#[async_trait]
impl OperationTransport for WorkspaceTools {
	async fn send(&self, outside: &mut OutsideTx, permit: DispatchPermit) -> TransportReport {
		outside
			.exclusive(async move || self.dispatch(permit).await)
			.await
	}
}

fn refused() -> TransportReport {
	TransportReport {
		observation: Observation::BeforeSend,
		reference: Uuid::new_v4().to_string(),
		output: super::tool_policy_refusal(),
		retry_after: None,
	}
}

impl WorkspaceTools {
	async fn admit(&self, permit: DispatchPermit) -> Result<Box<Admission>, TransportReport> {
		let auth = permit.authority();
		if auth.workspace_id != self.tools.workspace_id
			|| permit.call() != &self.expected
			|| self.configuration.validate().is_err()
		{
			return Err(refused());
		}
		let scope = self
			.authority
			.authenticate(self.credential.expose_secret())
			.await
			.map_err(|_| refused())?;
		if scope.id.workspace_id != auth.workspace_id
			|| scope.id.run_id != auth.run_id
			|| scope.execution_generation != auth.generation
			|| !scope.permits_service(&self.service)
		{
			return Err(refused());
		}
		match self
			.authority
			.admit_external(&scope, &self.service, permit)
			.await
		{
			Ok(ExternalAdmission::Admitted(request)) => Ok(request),
			Ok(ExternalAdmission::Reconnect { resource }) => Err(TransportReport {
				output: json!({"error":"connection_required","resource":resource,
                    "hint":aidash_domain::oauth_connections::reconnect(&resource)}),
				..refused()
			}),
			Ok(ExternalAdmission::Refused(reason)) => Err(TransportReport {
				output: json!({"error":reason.code,"available":reason.available}),
				..refused()
			}),
			Err(_) => Err(refused()),
		}
	}

	/// Keep the endpoint bound to the admitted service even when the actual
	/// network destination is a trusted broker. Never retry a brokered call directly.
	fn request(&self, admission: &Admission) -> Option<RequestBuilder> {
		let endpoint = match &self.configuration {
			ToolConfig::Http { endpoint, .. } | ToolConfig::Mcp { endpoint, .. } => endpoint,
			ToolConfig::Script(_) => return None,
		};
		let service = &admission.definition;
		let url = Url::parse(endpoint).ok()?;
		let base = Url::parse(&service.base_url).ok()?;
		let destination = tool_destination(&self.tools.origins, endpoint).ok()?;
		if admission.service != self.service
			|| admission.destination != destination
			|| destination == Destination::Forbidden
			|| url != base
			|| url.host_str()? != self.expected.destination
			|| !service.methods.iter().any(|method| method == "POST")
			|| (service.secret.is_some() && service.oauth_connection.is_some())
		{
			return None;
		}
		if let Some(resource) = &service.oauth_connection {
			aidash_domain::oauth_connections::validate_destination(resource, endpoint).ok()?;
			if service.authentication != Authentication::Bearer {
				return None;
			}
		}
		let attached = service.secret.is_some() || service.oauth_connection.is_some();
		match (&admission.credential, &admission.route) {
			(None, Some(route)) if attached && route.workspace_id == self.tools.workspace_id => {
				let url = egress::broker_url(route, &url, &base).ok()?;
				Some(
					self.tools
						.clients
						.permitted
						.post(url)
						.header(broker::SECRET_CALL, route.token.expose_secret()),
				)
			}
			(Some(secret), None) if attached => {
				let request = self.tools.client(endpoint).ok()?.post(url);
				match &service.authentication {
					Authentication::Bearer => Some(request.bearer_auth(secret.expose_secret())),
					Authentication::Header { name }
						if aidash_domain::workspace_secrets::header_valid(name) =>
					{
						Some(request.header(name, secret.expose_secret()))
					}
					_ => None,
				}
			}
			(None, None) if !attached => Some(self.tools.client(endpoint).ok()?.post(url)),
			_ => None,
		}
	}

	async fn dispatch(&self, permit: DispatchPermit) -> TransportReport {
		let started = Instant::now();
		let dispatch = permit.dispatch();
		let auth = *permit.authority();
		let admission = match self.admit(permit).await {
			Ok(admission) => admission,
			Err(refusal) => return refusal,
		};
		let admitted = Instant::now();
		let label = Label {
			service: self.service.clone(),
			method: "POST".into(),
		};
		let meter = &*admission.meter;
		// Record an actual service response status when known, otherwise
		// record a gateway refusal or upstream failure.
		let mut status = 0;
		let mut report = if let Some(request) = self.request(&admission)
			&& admission.permit.dispatch() == dispatch
			&& admission.permit.authority() == &auth
			&& admission.permit.call() == &self.expected
			&& let Ok(ttl) = (admission.expires_at - Utc::now()).to_std()
		{
			let wire = Wire {
				meter,
				label: &label,
				request,
				brokered: admission.route.is_some(),
				deadline: admitted + ttl.min(TOOL_TIMEOUT),
				sent: AtomicU64::new(0),
				received: AtomicU64::new(0),
			};
			let key = admission.permit.operation_id().to_string();
			let arguments = admission.permit.into_arguments();
			match &self.configuration {
				ToolConfig::Http { .. } => wire.http(&key, arguments, &mut status).await,
				ToolConfig::Mcp {
					tool_name,
					schema_digest,
					idempotency_argument,
					..
				} => {
					wire.mcp(
						tool_name,
						schema_digest,
						idempotency_argument.as_deref(),
						arguments,
						&mut status,
					)
					.await
				}
				ToolConfig::Script(_) => refused(),
			}
		} else {
			refused()
		};
		report.reference = admission.request.to_string();
		let error = match report.observation {
			Observation::BeforeSend => Some("not_sent"),
			Observation::McpSetupFailure => Some("mcp_setup_failed"),
			Observation::LostResponse => Some("lost_response"),
			_ => None,
		};
		if status == 0 {
			status = if report.observation == Observation::BeforeSend {
				403
			} else {
				502
			};
		}
		let times = RequestTimes {
			duration_ms: admitted.elapsed().as_millis() as u64,
			admission_ms: (admitted - started).as_millis() as u64,
			..Default::default()
		};
		egress::record_settling(meter, &label, status, times, error, &mut Settling::new()).await;
		report
	}
}

struct Wire<'a> {
	meter: &'a dyn Meter,
	label: &'a Label,
	request: RequestBuilder,
	brokered: bool,
	deadline: Instant,
	sent: AtomicU64,
	received: AtomicU64,
}

type Attempt<T> = Result<T, Observation>;

fn report(observation: Observation, output: Value) -> TransportReport {
	TransportReport {
		observation,
		reference: String::new(),
		output,
		retry_after: None,
	}
}

fn failed(observation: Observation) -> TransportReport {
	let message = match observation {
		Observation::BeforeSend | Observation::McpSetupFailure => "The tool call was not sent.",
		_ => aidash_domain::agent_result::CHANGE_MAY_HAVE_STARTED,
	};
	report(observation, json!({"message":message}))
}

impl Wire<'_> {
	async fn active(&self) -> bool {
		Instant::now() < self.deadline
			&& matches!(
				timeout_at(self.deadline, self.meter.check_active()).await,
				Ok(Ok(()))
			)
	}

	// Poll the *same* future after a liveness probe, including while waiting
	// for response headers or a chunk on an otherwise silent stream.
	async fn live<T>(&self, io: impl Future<Output = T>) -> Attempt<T> {
		let mut io = std::pin::pin!(io);
		loop {
			let now = Instant::now();
			if now >= self.deadline {
				return Err(Observation::LostResponse);
			}
			let probe = (now + Duration::from_millis(250)).min(self.deadline);
			if let Ok(value) = timeout_at(probe, &mut io).await {
				return Ok(value);
			}
			if !self.active().await {
				return Err(Observation::LostResponse);
			}
		}
	}

	async fn debit(&self, direction: Direction, bytes: usize) -> bool {
		let counter = match direction {
			Direction::Sent => &self.sent,
			Direction::Received => &self.received,
		};
		let bytes = bytes as u64;
		let cumulative = counter.fetch_add(bytes, Ordering::Relaxed) + bytes;
		egress::charge_settling(
			self.meter,
			self.label,
			direction,
			bytes,
			cumulative,
			&mut Settling::new(),
		)
		.await == Settled::Charged
	}

	async fn post(&self, request: RequestBuilder, payload: Value) -> Attempt<Response> {
		let bytes = serde_json::to_vec(&payload).map_err(|_| Observation::BeforeSend)?;
		let count = bytes.len();
		let (client, request) = request
			.header("content-type", "application/json")
			.body(bytes)
			.build_split();
		let request = request.map_err(|_| Observation::BeforeSend)?;
		if !self.active().await || !self.debit(Direction::Sent, count).await || !self.active().await
		{
			return Err(Observation::BeforeSend);
		}
		let response = self.live(client.execute(request)).await?.map_err(|error| {
			if error.is_connect() || crate::keyless::refused(&error) {
				Observation::BeforeSend
			} else {
				Observation::LostResponse
			}
		})?;
		if self.brokered
			&& let Some(failure) = broker::BrokerFailure::from_headers(response.headers())
		{
			return Err(match failure.code {
				broker::BrokerCode::UpstreamUnreachable | broker::BrokerCode::Unavailable => {
					Observation::LostResponse
				}
				_ => Observation::BeforeSend,
			});
		}
		Ok(response)
	}

	async fn chunk(&self, response: &mut Response) -> Attempt<Option<bytes::Bytes>> {
		let chunk = self
			.live(response.chunk())
			.await?
			.map_err(|_| Observation::LostResponse)?;
		if let Some(bytes) = &chunk
			&& !self.debit(Direction::Received, bytes.len()).await
		{
			return Err(Observation::LostResponse);
		}
		Ok(chunk)
	}

	async fn body(&self, mut response: Response, limit: usize) -> Attempt<Vec<u8>> {
		let mut bytes = Vec::new();
		while let Some(chunk) = self.chunk(&mut response).await? {
			if chunk.len() > limit - bytes.len() {
				return Err(Observation::LostResponse);
			}
			bytes.extend_from_slice(&chunk);
		}
		Ok(bytes)
	}

	async fn status(&self, mut response: Response, observation: Observation) -> TransportReport {
		let status = response.status().as_u16();
		if status == 429 {
			let mut result = failed(observation);
			result.output = json!({"message":"The service rate limited this request."});
			result.retry_after = super::tool_retry_after(response.headers());
			return result;
		}
		let mut bytes = Vec::new();
		while bytes.len() < 4096
			&& let Ok(Some(chunk)) = self.chunk(&mut response).await
		{
			bytes.extend_from_slice(&chunk[..chunk.len().min(4096 - bytes.len())]);
		}
		report(
			observation,
			super::status_receipt(
				status,
				super::bounded_tool_body(&bytes),
				status == 408 || !(400..500).contains(&status),
			),
		)
	}

	async fn http(&self, key: &str, arguments: Value, status: &mut u16) -> TransportReport {
		let Some(request) = self.request.try_clone() else {
			return refused();
		};
		let response = match self
			.post(request.header("idempotency-key", key), arguments)
			.await
		{
			Ok(response) => response,
			Err(error) => return failed(error),
		};
		*status = response.status().as_u16();
		let observation = Observation::Http(*status);
		if !response.status().is_success() {
			return self.status(response, observation).await;
		}
		// The HTTP receipt is the successful status itself. A missing body
		// cannot take away that receipt or authorize a replay.
		let output = self
			.body(response, 256_000)
			.await
			.ok()
			.and_then(|bytes| serde_json::from_slice(&bytes).ok())
			.map_or_else(
				|| json!({"message":"The call succeeded but its result could not be read."}),
				outside_body,
			);
		report(observation, output)
	}
}
