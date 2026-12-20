//! Admit and reconcile a single external exchange through the Runner journal.
use crate::{
	Error, Result,
	ports::capabilities::{
		AcceptedOperation, OperationAdmissionScope,
		reconciliation::{
			ExternalAgentPermission, OperationReconciliationScope, PermissionVerdict,
		},
		runner::RunnerTransport,
	},
};
use aidash_domain::{
	RunControl, RunMetadata,
	capabilities::operations::reconciliation::Snapshot,
	external_agent::{ClaudeAuthMode, Delegation, Harness, JOBS_PATH, TOOL, permission},
	registry::rules::digest,
	tenant_secrets::UNAVAILABLE,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) mod files;
mod login;
mod replay;
pub use files::{ResolvedMaterial, TransferFile};
pub use login::job as login_job;
pub use replay::job as replay_job;
pub use replay::replayed_records;

/// Transient per-operation Egress Gateway endpoint + token injected into the
/// Runner job payload for Claude Code in `ApiKeyGateway` mode. Never persisted
/// in PostgreSQL or included in `Debug` logs.
#[derive(Clone, Serialize, Deserialize)]
pub struct ExternalAgentGateway {
	pub base_url: String,
	pub headers: BTreeMap<String, String>,
}

impl std::fmt::Debug for ExternalAgentGateway {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let redacted: BTreeMap<&str, &str> = self
			.headers
			.keys()
			.map(|key| (key.as_str(), "[redacted]"))
			.collect();
		f.debug_struct("ExternalAgentGateway")
			.field("base_url", &self.base_url)
			.field("headers", &redacted)
			.finish()
	}
}

/// A settled exchange from the current Run and external account.
pub struct Continuation {
	pub delegation_id: Uuid,
	pub session: String,
	pub model: Option<String>,
	pub materials: Vec<ResolvedMaterial>,
}

pub async fn admit<O: Send>(
	scope: &mut dyn OperationAdmissionScope<O>,
	run: &RunMetadata,
	profile: &str,
	key: &str,
	seconds: u64,
	input: Value,
) -> Result<Value> {
	let delegation: Delegation = serde_json::from_value(input.clone())
		.map_err(|_| Error::Invalid("invalid External Agent delegation arguments".into()))?;
	if delegation.prompt.trim().is_empty() {
		return Err(Error::Invalid(
			"External Agent delegation requires a prompt".into(),
		));
	}
	let fingerprint = digest(&json!([TOOL, run.id, profile, input]));
	if let Some((previous, expected)) = scope.previous(key).await? {
		if expected != fingerprint {
			return Err(Error::Conflict("IDEMPOTENCY_CONFLICT".into()));
		}
		return scope.result(&previous, 0).await;
	}
	if !scope.limits().admission || run.phase.is_terminal() || run.control != RunControl::Active {
		return Err(Error::Conflict(
			"External Agent delegation requires an active Run".into(),
		));
	}
	let continuation = match delegation.continue_from_exchange {
		Some(exchange) => Some(
			scope
				.external_agent_continuation(exchange, profile, &delegation.harness)
				.await?,
		),
		None => None,
	};
	let mut materials = Vec::new();
	let (delegation_id, session, model) = if let Some(prior) = continuation {
		for prior in prior.materials {
			let current = scope.resolve_external_material(prior.source).await?;
			if current.file.digest != prior.file.digest || current.file.size != prior.file.size {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
			materials.push(ResolvedMaterial {
				source: current.source,
				file: prior.file,
			});
		}
		(
			Some(prior.delegation_id),
			Some(prior.session),
			delegation.model.or(prior.model),
		)
	} else {
		(None, None, delegation.model)
	};
	let inherited_count = materials.len();
	for source in delegation.materials {
		if materials[..inherited_count]
			.iter()
			.all(|previous| previous.source != source)
		{
			materials.push(scope.resolve_external_material(source).await?);
		}
	}
	let mut paths = std::collections::BTreeSet::new();
	let limits = scope.limits();
	if materials.len() > 1024
		|| materials
			.iter()
			.any(|material| !paths.insert(&material.file.path))
		|| materials
			.iter()
			.try_fold(0u64, |total, material| {
				total.checked_add(material.file.size)
			})
			.is_none_or(|size| size > limits.working_bytes.min(1 << 30))
	{
		return Err(Error::Invalid(
			"External Agent material selection exceeds the workspace limits or repeats a file"
				.into(),
		));
	}
	let mut prompt = delegation.prompt;
	if !materials.is_empty() {
		prompt.push_str(
			"\n\nThe selected materials are available at these paths relative to your working directory:",
		);
		for material in &materials {
			prompt.push_str("\n- ");
			prompt.push_str(&material.file.path);
		}
	}
	let mut job = json!({"harness": delegation.harness, "timeout_seconds": seconds.clamp(1, 3600),
		"request": {"operation": "prompt", "text": prompt, "model": model}});
	if let Some(session) = session {
		job["request"]["session"] = json!(session);
	}
	if serde_json::to_vec(&job)?.len() > 1024 * 1024 {
		return Err(Error::Invalid(
			"External Agent job exceeds the Runner limit".into(),
		));
	}
	scope.admit_sandboxed_tool().await?;
	let id = scope.operation_id();
	let epoch = scope.area().epoch;
	let operation = scope
		.accept(AcceptedOperation {
			id,
			key: key.to_owned(),
			digest: fingerprint,
			kind: TOOL.into(),
			epoch,
			input: json!({"profile_id":profile, "job":job, "delegation":input, "materials":materials,
				"delegation_id":delegation_id.unwrap_or(id), "continuation_of":delegation.continue_from_exchange}),
		})
		.await?;
	scope.result(&operation, 0).await
}

pub fn view(id: Uuid, state: &str, result: &Value) -> Value {
	let mut output = result.clone();
	if let Some(object) = output.as_object_mut() {
		object.remove("dispatch_pending");
		if object.remove("login").is_some() && matches!(state, "running" | "cancelling") {
			object.insert("status".into(), json!(state));
		}
		if object.remove(replay::CHECKPOINT).is_some() && matches!(state, "running" | "cancelling")
		{
			object.insert("status".into(), json!(state));
		}
		object.remove("runner_acknowledged");
		object.insert("operation_id".into(), json!(id));
		object.entry("status").or_insert_with(|| json!(state));
	}
	output
}

#[derive(Deserialize)]
struct Observation {
	#[serde(default)]
	operation_id: Option<Uuid>,
	#[serde(rename = "status")]
	state: State,
	#[serde(default)]
	reply: Option<Reply>,
	#[serde(default)]
	artifacts: Vec<TransferFile>,
	artifacts_error: Option<String>,
	/// The harness's permission requests still waiting for an answer.
	#[serde(default)]
	permissions: Vec<PendingPermission>,
}

#[derive(Deserialize)]
struct PendingPermission {
	id: String,
	#[serde(default)]
	kind: Option<String>,
	#[serde(default)]
	title: Option<String>,
	#[serde(default)]
	locations: Vec<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
	AwaitingFiles,
	Accepted,
	Starting,
	Dispatching,
	Retiring,
	Completed,
	Cancelled,
	Failed,
	Uncertain,
	Absent,
}
impl State {
	fn settled(self) -> bool {
		matches!(
			self,
			Self::Completed | Self::Cancelled | Self::Failed | Self::Uncertain
		)
	}
}

#[derive(Deserialize)]
struct Reply {
	status: String,
	reason: Option<String>,
	resets_at_unix: Option<i64>,
	prompt_queued: bool,
	agent_name: Option<String>,
	agent_version: Option<String>,
	model: Option<String>,
	session: Option<String>,
	history_truncated: bool,
	records: Vec<Value>,
}

/// Observed points in the live root turn. These are the worker's timestamps;
/// replay, child sessions, and inferred times do not contribute measurements.
#[derive(Serialize)]
struct TurnObservation {
	queued_at_unix_ms: u64,
	#[serde(skip_serializing_if = "Option::is_none")]
	first_response_at_unix_ms: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	stopped_at_unix_ms: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	first_response_ms: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	turn_ms: Option<u64>,
}

impl Reply {
	fn turn_observation(&self, timeout_ms: u64) -> Option<TurnObservation> {
		let session = self.session.as_deref().filter(|_| self.prompt_queued)?;
		let mut records = self
			.records
			.iter()
			.filter(|record| record["session_id"] == session);
		let queued = records.find(|record| {
			record["source"] == "client"
				&& record["method"] == "session/prompt"
				&& record["payload"]["phase"] == "queued"
		})?;
		let queued_at_unix_ms = queued["observed_at_unix_ms"].as_u64()?;
		let mut first_response = None;
		let mut stopped_at_unix_ms = None;
		for record in records.filter(|record| record["source"] == "live") {
			if record["method"] == "session/prompt" && record["payload"]["phase"] == "response" {
				if self.status == "stopped"
					&& self
						.reason
						.as_deref()
						.is_some_and(|reason| record["payload"]["stopReason"] == reason)
				{
					stopped_at_unix_ms = record["observed_at_unix_ms"].as_u64();
				}
				break;
			}
			if first_response.is_none()
				&& record["method"] == "session/update"
				&& record["payload"]["sessionUpdate"] == "agent_message_chunk"
				&& record["payload"]["content"].is_object()
			{
				first_response = Some(record);
			}
		}
		let first_response_at_unix_ms =
			first_response.and_then(|record| record["observed_at_unix_ms"].as_u64());
		let elapsed = |observed: Option<u64>| {
			observed?
				.checked_sub(queued_at_unix_ms)
				.filter(|ms| *ms <= timeout_ms)
		};
		Some(TurnObservation {
			queued_at_unix_ms,
			first_response_at_unix_ms,
			stopped_at_unix_ms,
			first_response_ms: elapsed(
				first_response_at_unix_ms
					.filter(|first| stopped_at_unix_ms.is_none_or(|stop| *first <= stop)),
			),
			turn_ms: elapsed(stopped_at_unix_ms),
		})
	}

	fn result(&self, operation: &Snapshot) -> Value {
		let mut response = String::new();
		let mut response_truncated = false;
		for record in &self.records {
			if record["method"] == "session/update"
				&& record["source"] == "live"
				&& self
					.session
					.as_deref()
					.is_some_and(|id| record["session_id"] == id)
				&& record["payload"]["sessionUpdate"] == "agent_message_chunk"
				&& let Some(text) = record["payload"]["content"]["text"].as_str()
			{
				let mut end = text.len().min(16_384usize.saturating_sub(response.len()));
				while !text.is_char_boundary(end) {
					end -= 1;
				}
				response.push_str(&text[..end]);
				if end < text.len() {
					response_truncated = true;
					break;
				}
			}
		}
		let status = match (
			self.status.as_str(),
			self.reason.as_deref(),
			self.prompt_queued,
		) {
			("stopped", Some("cancelled"), _)
			| ("failed", Some("cancelled_before_prompt"), false) => "cancelled",
			("stopped", _, _) => "completed",
			("failed", Some("authentication_required"), _) => "authentication_required",
			("failed", Some("allowance_exhausted"), _) => "allowance_exhausted",
			("failed", _, true) => "uncertain",
			_ => "failed",
		};
		let mut result = json!({"status": status, "harness": operation.input["job"]["harness"], "session": self.session,
			"external_agent": self.agent_name, "agent_version": self.agent_version, "model": self.model,
			"stop_reason": self.reason, "response": response, "response_truncated": response_truncated,
			"history_truncated": self.history_truncated, "prompt_queued": self.prompt_queued,
			"effects_may_have_occurred": status == "uncertain" ||
				matches!(status, "authentication_required" | "allowance_exhausted") && self.prompt_queued,
			"exchange_id": (!self.records.is_empty()).then_some(operation.id),
			"termination_confirmed": true, "runner_acknowledged": false});
		result["delegation_id"] = if operation.input["delegation_id"].is_null() {
			json!(operation.id)
		} else {
			operation.input["delegation_id"].clone()
		};
		if let Some(previous) = operation.input["continuation_of"].as_str() {
			result["previous_exchange_id"] = json!(previous);
		}
		let timeout_ms = operation.input["job"]["timeout_seconds"]
			.as_u64()
			.unwrap_or(3600)
			.min(3600)
			* 1000;
		if let Some(turn) = self.turn_observation(timeout_ms) {
			result["turn_observation"] = json!(turn);
		}
		if status == "allowance_exhausted" {
			result["allowance_resets_at"] = json!(
				self.resets_at_unix
					.and_then(|unix| chrono::DateTime::from_timestamp(unix, 0))
			);
		}
		result
	}
}

pub(crate) async fn reconcile(
	scope: &mut dyn OperationReconciliationScope,
	run: &RunMetadata,
	mut operation: Snapshot,
) -> Result<()> {
	let id = operation.id;
	let before = operation.state.clone();
	let cancelling = operation.cancelling(scope.limits(), run);
	if !cancelling {
		if !scope.configuration().await?.permits(TOOL) {
			return Err(Error::Forbidden);
		}
		scope.require_builtin(TOOL).await?;
	}
	if operation.state == "prepared" {
		if cancelling {
			settled(&mut operation, "cancelled", true);
		} else {
			let health = scope.request("GET", JOBS_PATH, None).await?;
			if health["protocol"] != "aidash-external-agent-jobs/1" || health["verified"] != true {
				return Err(Error::upstream(
					crate::upstream::Service::Runner,
					"check External Agent runner readiness",
					"External Agent runner is not ready",
				));
			}
			let identity = scope.request("GET", "/v1/health", None).await?;
			operation.runner_instance = Some(instance(&identity)?.to_owned());
			operation.state = "submitted".into();
			operation.result = json!({"dispatch_pending": true});
		}
		return scope.persist(&operation).await;
	}
	let health = scope.request("GET", "/v1/health", None).await?;
	if operation.runner_instance.as_deref() != Some(instance(&health)?) {
		if !replay::abandoned(&mut operation) {
			settled(&mut operation, "uncertain", false);
		}
		return scope.persist(&operation).await;
	}
	if !operation.result["login"].is_null() {
		let login = serde_json::from_value::<login::Login>(operation.result["login"].clone())?;
		login.drive(scope, &mut operation, cancelling).await?;
		return persist(scope, &operation, &before).await;
	}
	if let Some(recovery) = replay::load(&operation.result)? {
		recovery
			.drive(scope, run.id, &mut operation, cancelling)
			.await?;
		return persist(scope, &operation, &before).await;
	}
	let path = format!("{JOBS_PATH}/{id}");
	let observed = if cancelling {
		scope
			.request("POST", &format!("{path}/cancel"), None)
			.await?
	} else if operation.result["dispatch_pending"] == true {
		let materials: Vec<ResolvedMaterial> = if operation.input["materials"].is_null() {
			vec![]
		} else {
			serde_json::from_value(operation.input["materials"].clone())?
		};
		let mut body = crate::ports::capabilities::runner::external_job(id, &operation.input);
		if operation.input["job"]["request"]["operation"] == "prompt"
			&& let Some(wait) = scope.external_agent_permission_wait_seconds()
		{
			body["job"]["permission_wait_seconds"] = json!(wait.clamp(1, 3_600));
		}
		if api_key_gateway_active(scope, &operation) {
			match scope.external_agent_claude_gateway(id).await {
				Ok(Some(gateway)) => {
					body["job"]["gateway"] = serde_json::to_value(gateway)?;
				}
				Ok(None) => {
					api_key_required(&mut operation);
					return persist(scope, &operation, &before).await;
				}
				Err(ref error) if is_secret_unavailable(error) => {
					api_key_required(&mut operation);
					return persist(scope, &operation, &before).await;
				}
				Err(error) => return Err(error),
			}
		}
		if !materials.is_empty() {
			body["files"] = json!(materials.iter().map(|item| &item.file).collect::<Vec<_>>());
		}
		scope.request("POST", JOBS_PATH, Some(body)).await?
	} else {
		scope.request("GET", &path, None).await?
	};
	let observation = verify_observation(id, observed)?;
	match observation.state {
		State::AwaitingFiles => {
			let materials = serde_json::from_value::<Vec<ResolvedMaterial>>(
				operation.input["materials"].clone(),
			)?;
			match files::upload(scope, &path, &materials).await {
				Ok(()) => {
					scope
						.request("POST", &format!("{path}/start"), None)
						.await?;
					operation.state = "running".into();
					operation.result = json!({});
				}
				Err(Error::Conflict(message)) if message == "FILE_CHANGED" => {
					scope
						.request("POST", &format!("{path}/cancel"), None)
						.await?;
					settled(&mut operation, "failed", true);
					operation.result["error"] = json!("FILE_CHANGED");
				}
				Err(error) => return Err(error),
			}
		}
		State::Completed => {
			let reply = observation.reply.ok_or_else(|| {
				Error::upstream(
					crate::upstream::Service::Runner,
					"read External Agent reply",
					"missing ACP reply",
				)
			})?;
			let mut result = reply.result(&operation);
			if !observation.artifacts.is_empty() && !cancelling {
				match scope
					.retain_external_artifacts(id, &observation.artifacts)
					.await
				{
					Ok(artifacts) => result["artifacts"] = artifacts,
					Err(Error::Invalid(message)) => result["artifacts_error"] = json!(message),
					Err(Error::Conflict(message)) if message == "OBJECT_INTEGRITY" => {
						result["artifacts_error"] =
							json!("External Agent artifact integrity check failed");
					}
					Err(error) => return Err(error),
				}
			}
			if let Some(error) = observation.artifacts_error {
				result["artifacts_error"] = json!(error);
			}
			if !reply.records.is_empty() {
				scope
					.record_external_agent_history(run.id, id, reply.records)
					.await?;
			}
			let disconnected =
				matches!(reply.reason.as_deref(), Some("disconnected" | "timed_out"));
			let recovering = !cancelling
				&& disconnected
				&& result["status"] == "uncertain"
				&& replay::start(&mut result, reply.session.as_deref())?;
			let claude_api_key_gateway = api_key_gateway_active(scope, &operation);
			operation.state = match result["status"].as_str() {
				Some("authentication_required") if claude_api_key_gateway => {
					let missing = !reply.prompt_queued;
					result["status"] = json!(if missing {
						"anthropic_api_key_required"
					} else {
						"anthropic_api_key_rejected"
					});
					result["message"] = json!(if missing {
						"Claude Code requires an active Tenant Secret named 'anthropic_api_key' permitting api.anthropic.com."
					} else {
						"Anthropic rejected the configured 'anthropic_api_key' Tenant Secret. Update the secret and try again."
					});
					"failed"
				}
				Some("authentication_required")
					if !cancelling
						&& scope.request("GET", JOBS_PATH, None).await?["sign_in"] == true =>
				{
					result["login"] = serde_json::to_value(login::Login::new())?;
					"running"
				}
				Some("authentication_required" | "allowance_exhausted") => "failed",
				Some("uncertain") if recovering => "running",
				Some(status) => status,
				None => "failed",
			}
			.into();
			operation.result = result;
		}
		State::Cancelled => settled(&mut operation, "cancelled", true),
		State::Failed => settled(&mut operation, "failed", true),
		State::Uncertain => {
			settled(&mut operation, "uncertain", true);
			let mut session = None;
			if let Some(reply) = observation.reply.filter(|reply| !reply.records.is_empty()) {
				let mut result = reply.result(&operation);
				result["status"] = json!("uncertain");
				result["effects_may_have_occurred"] = json!(true);
				result["history_truncated"] = json!(true);
				result["stop_reason"] = reply
					.records
					.iter()
					.find(|record| {
						record["source"] == "live"
							&& record["method"] == "session/prompt"
							&& record["payload"]["phase"] == "response"
							&& reply
								.session
								.as_deref()
								.is_some_and(|session| record["session_id"] == session)
							&& record["payload"]["stopReason"].is_string()
					})
					.map_or(Value::Null, |record| {
						record["payload"]["stopReason"].clone()
					});
				if !reply.prompt_queued {
					result["prompt_queued"] = Value::Null;
				}
				session = reply.session;
				scope
					.record_external_agent_history(run.id, id, reply.records)
					.await?;
				operation.result = result;
			}
			let known = session
				.as_deref()
				.or_else(|| operation.input["job"]["request"]["session"].as_str());
			if !cancelling && replay::start(&mut operation.result, known)? {
				operation.state = "running".into();
				operation.result["status"] = json!("uncertain");
			}
		}
		State::Absent => settled(&mut operation, "uncertain", false),
		State::Accepted | State::Starting | State::Dispatching | State::Retiring => {
			operation.state = if cancelling { "cancelling" } else { "running" }.into();
			operation.result = json!({});
			if !cancelling && !observation.permissions.is_empty() {
				answer_permissions(scope, &operation, &path, &observation.permissions).await?;
			}
		}
	}
	persist(scope, &operation, &before).await
}

/// Answer each permission request the harness is waiting on, as the person's
/// Approval Mode and Approval Rules decide it. A request still waiting for the
/// person is asked again on the next pass; the harness rejects it itself when
/// it waits too long, when the job stops or when this server is unreachable.
async fn answer_permissions(
	scope: &mut dyn OperationReconciliationScope,
	operation: &Snapshot,
	path: &str,
	pending: &[PendingPermission],
) -> Result<()> {
	let harness = operation.input["job"]["harness"]
		.as_str()
		.unwrap_or("external_agent")
		.to_owned();
	for item in pending {
		let request = ExternalAgentPermission {
			job: operation.id,
			request: item.id.clone(),
			harness: harness.clone(),
			kind: item.kind.clone(),
			title: item.title.clone(),
			locations: item.locations.clone(),
			action: aidash_domain::external_agent::permission::action_of(item.kind.as_deref()),
		};
		let verdict = match scope.external_agent_permission(request).await {
			Ok(verdict) => verdict,
			// Authority is gone or the Run ended: nothing is allowed.
			Err(Error::Forbidden | Error::Conflict(_)) => PermissionVerdict::Reject,
			Err(error) => return Err(error),
		};
		let answer = match verdict {
			PermissionVerdict::Allow => permission::Answer::AllowOnce,
			PermissionVerdict::Reject => permission::Answer::RejectOnce,
			PermissionVerdict::Pending => continue,
		};
		match scope
			.request(
				"POST",
				&format!("{path}/permissions/{}", item.id),
				Some(json!({"answer": answer})),
			)
			.await
		{
			Ok(_) => {}
			// Answered or closed meanwhile: the harness already has its answer.
			Err(Error::Conflict(_)) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(())
}

async fn persist(
	scope: &mut dyn OperationReconciliationScope,
	operation: &Snapshot,
	previous: &str,
) -> Result<()> {
	scope.persist(operation).await?;
	if previous != operation.state {
		scope
			.event(json!({"operation_id": operation.id, "status": operation.state, "kind": TOOL}))
			.await?;
	}
	Ok(())
}

fn instance(health: &Value) -> Result<&str> {
	health["instance"]
		.as_str()
		.filter(|value| !value.is_empty())
		.ok_or_else(|| {
			Error::upstream(
				crate::upstream::Service::Runner,
				"read External Agent runner identity",
				"invalid External Agent runner identity",
			)
		})
}

fn verify_observation(id: Uuid, value: Value) -> Result<Observation> {
	let observed: Observation = serde_json::from_value(value).map_err(|_| {
		Error::upstream(
			crate::upstream::Service::Runner,
			"read External Agent runner observation",
			"invalid External Agent runner response",
		)
	})?;
	if !matches!(observed.state, State::Absent) && observed.operation_id != Some(id) {
		return Err(Error::upstream(
			crate::upstream::Service::Runner,
			"read External Agent runner observation",
			"External Agent runner operation changed",
		));
	}
	Ok(observed)
}

fn settled(operation: &mut Snapshot, status: &str, confirmed: bool) {
	operation.state = status.into();
	operation.result = json!({"termination_confirmed": confirmed, "runner_acknowledged": !confirmed || operation.runner_instance.is_none(),
		"effects_may_have_occurred": status == "uncertain"});
}

pub(super) fn api_key_gateway_active(
	scope: &dyn OperationReconciliationScope,
	operation: &Snapshot,
) -> bool {
	serde_json::from_value::<Harness>(operation.input["job"]["harness"].clone()).ok()
		== Some(Harness::ClaudeCode)
		&& scope.external_agent_claude_auth_mode() == ClaudeAuthMode::ApiKeyGateway
}

pub(super) fn is_secret_unavailable(error: &Error) -> bool {
	matches!(error, Error::Invalid(message) if message == UNAVAILABLE)
		|| crate::tenant_secrets::personal_error_value(error).is_some()
}

fn api_key_required(operation: &mut Snapshot) {
	operation.state = "failed".into();
	operation.result = json!({
		"status": "anthropic_api_key_required",
		"harness": operation.input["job"]["harness"],
		"termination_confirmed": true,
		"runner_acknowledged": true,
		"effects_may_have_occurred": false,
		"message": "Claude Code requires an active Tenant Secret named 'anthropic_api_key' permitting api.anthropic.com.",
	});
}

pub async fn cancel(
	transport: &dyn RunnerTransport,
	id: Uuid,
	digest: &str,
	runner_instance: &str,
) -> Result<(Value, Vec<Value>)> {
	let before = transport.request("GET", "/v1/health", None).await?;
	if instance(&before)? != runner_instance {
		return Err(Error::Conflict("External Agent runner changed".into()));
	}
	let reply = transport
		.request("POST", &format!("{JOBS_PATH}/{id}/cancel"), None)
		.await?;
	let after = transport.request("GET", "/v1/health", None).await?;
	if instance(&after)? != runner_instance {
		return Err(Error::Conflict("External Agent runner changed".into()));
	}
	let observed = verify_observation(id, reply)?;
	let status = match observed.state {
		State::Cancelled => "cancelled",
		State::Failed => "failed",
		_ => "uncertain",
	};
	Ok((
		json!({"operation_id":id,"digest":digest,"status":status,
			"termination_confirmed":observed.state.settled(),
			"executed":!matches!(observed.state, State::Cancelled | State::Failed),
			"history_truncated":observed.reply.as_ref().is_some_and(|reply| reply.history_truncated)}),
		observed.reply.map_or_else(Vec::new, |reply| reply.records),
	))
}

pub(crate) fn runner_acknowledgement(id: Uuid) -> String {
	format!("{JOBS_PATH}/{id}/ack")
}

async fn acknowledge(scope: &mut dyn OperationReconciliationScope, job: Uuid) -> Result<()> {
	let reply = scope
		.request("POST", &runner_acknowledgement(job), None)
		.await?;
	if reply["acknowledged"] != true {
		return Err(Error::upstream(
			crate::upstream::Service::Runner,
			"acknowledge External Agent job",
			"External Agent runner did not acknowledge",
		));
	}
	Ok(())
}

#[test]
fn runner_accepts_external_job() {
	let cases: Value = serde_json::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../../runner/fixtures/runner-responses.json"
	)))
	.unwrap();
	let case = cases
		.as_array()
		.unwrap()
		.iter()
		.find(|v| v["path"] == JOBS_PATH)
		.unwrap();
	let observation: Observation = serde_json::from_str(case["wire"].as_str().unwrap()).unwrap();
	assert!(matches!(observation.state, State::Accepted));
	assert_eq!(observation.operation_id, Some(Uuid::from_u128(14)));
}
