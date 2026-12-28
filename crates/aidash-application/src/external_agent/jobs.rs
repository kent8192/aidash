//! Admit and reconcile a single external exchange through the Runner journal.
use super::{observations::RunnerCapabilities, refused};
use crate::{
	Error, Result,
	ports::capabilities::{
		AcceptedOperation, OperationAdmissionScope,
		execution_pod::ExecutionPodErrorCode as Code,
		reconciliation::{
			ExternalAgentPermission, Loaded, OperationReconciliationRepository,
			OperationReconciliationScope, PermissionVerdict, SignInStart, in_scope,
		},
		runner::RunnerTransport,
	},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	RunControl, RunMetadata,
	capabilities::operations::reconciliation::Snapshot,
	external_agent::{
		AcpProfileKey, AcpProfileMode, CLAUDE_API_KEY_SECRET, ClaudeAuthMode, Delegation,
		ExternalAgentAuthorizationBasis, ExternalAgentSnapshot, Harness, JOBS_PATH, Material,
		SecretOwnerScope, TOOL, permission,
	},
	registry::rules::digest,
	tenant_secrets::UNAVAILABLE,
	tool::outside::external_agent::{Admission, CAUSE, MATERIAL_CHANGED},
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

/// Whose API key a Gateway-mode job uses. It is saved with the Operation before the
/// job is first sent. A missing owner proves nothing: ask the Runner for the job.
const GATEWAY_KEY_OWNER: &str = "gateway_key_owner";

/// The owner of the API key that `result`'s job was sent with.
pub fn gateway_key_owner(result: &Value) -> Option<SecretOwnerScope> {
	serde_json::from_value(result[GATEWAY_KEY_OWNER].clone()).ok()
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
		.map_err(|_| Error::from(refused(Admission::ArgumentsInvalid)))?;
	if delegation.prompt.trim().is_empty() {
		return Err(refused(Admission::PromptRequired).into());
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
				return Err(refused(Admission::ContinuedMaterialChanged).into());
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
	if !delegation.materials.iter().all(Material::selectable) {
		return Err(refused(Admission::MaterialKind).into());
	}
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
		return Err(refused(Admission::MaterialLimits).into());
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
		return Err(refused(Admission::JobTooLarge).into());
	}
	scope.admit_sandboxed_tool().await?;
	let credential_generation = scope
		.external_agent_credential_generation(delegation.harness)
		.await?;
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
				"credential_generation":credential_generation,
				"delegation_id":delegation_id.unwrap_or(id), "continuation_of":delegation.continue_from_exchange}),
		})
		.await?;
	scope.result(&operation, 0).await
}

/// Request parameters for admitting a direct External Agent seat ACP job without
/// a wrapper Aidash LLM or `external_agent_delegate` tool permission (ADR 0252).
pub struct DirectSeatAdmission {
	pub profile_id: String,
	pub profile_key: AcpProfileKey,
	pub credential_generation: u64,
	pub seat: ExternalAgentSnapshot,
	pub key: String,
	pub seconds: u64,
	pub prompt: String,
	pub continue_from_exchange: Option<Uuid>,
	pub materials: Vec<ResolvedMaterial>,
	pub output_prefix: Option<String>,
}

/// Admit a direct `RunTarget::ExternalAgent` ACP operation (ADR 0252 §1).
pub async fn admit_direct_seat<O: Send>(
	scope: &mut dyn OperationAdmissionScope<O>,
	run: &RunMetadata,
	request: DirectSeatAdmission,
) -> Result<Value> {
	request.profile_key.validate()?;
	if request.prompt.trim().is_empty() {
		return Err(Error::Invalid(
			"External Agent seat requires a non-empty prompt".into(),
		));
	}
	let fingerprint = digest(&json!([
		TOOL,
		"direct_seat",
		run.id,
		request.profile_id,
		request.seat,
		request.prompt,
		request.continue_from_exchange,
		request.materials,
		request.output_prefix,
	]));
	if let Some((previous, expected)) = scope.previous(&request.key).await? {
		if expected != fingerprint {
			return Err(Error::Conflict("IDEMPOTENCY_CONFLICT".into()));
		}
		return scope.result(&previous, 0).await;
	}
	if !scope.limits().admission || run.phase.is_terminal() || run.control != RunControl::Active {
		return Err(Error::Conflict(
			"External Agent seat requires an active Run".into(),
		));
	}
	let continuation = match request.continue_from_exchange {
		Some(exchange) => Some(
			scope
				.external_agent_continuation(exchange, &request.profile_id, &request.seat.harness)
				.await?,
		),
		None => None,
	};
	let mut materials = Vec::new();
	let (delegation_id, session, model) = if let Some(prior) = continuation {
		for prior in prior.materials {
			// The item's files move on with every turn, also by this seat's own hand.
			// The caller lists their current versions again.
			if matches!(prior.source, Material::Scratch { .. }) {
				continue;
			}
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
			request.seat.model.clone().or(prior.model),
		)
	} else {
		(None, None, request.seat.model.clone())
	};
	let inherited_count = materials.len();
	for material in request.materials {
		if materials[..inherited_count]
			.iter()
			.all(|previous| previous.source != material.source)
		{
			materials.push(material);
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
	let mut prompt = request.prompt;
	if let Some(guidance) = request
		.seat
		.guidance
		.as_deref()
		.filter(|g| !g.trim().is_empty())
	{
		prompt.push_str("\n\nSeat guidance:\n");
		prompt.push_str(guidance);
	}
	if !materials.is_empty() {
		prompt.push_str(
			"\n\nThe admitted inputs are available at these paths relative to your working directory:",
		);
		for material in &materials {
			prompt.push_str("\n- ");
			prompt.push_str(&material.file.path);
			match &material.source {
				Material::Scratch { path, .. } => {
					prompt.push_str(" (from /work/");
					prompt.push_str(path);
					prompt.push(')');
				}
				Material::Drive { node, path, .. } => {
					prompt.push_str(&format!(" (from the Drive of {node}: {path})"));
				}
				Material::File { .. } | Material::Attachment { .. } => {}
			}
		}
	}
	let mut job = json!({
		"harness": request.seat.harness,
		"timeout_seconds": request.seconds.clamp(1, 3600),
		"request": {"operation": "prompt", "text": prompt, "model": model}
	});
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
			key: request.key,
			digest: fingerprint,
			kind: TOOL.into(),
			epoch,
			input: json!({
				"profile_id": request.profile_id,
				"profile_key": request.profile_key,
				"credential_generation": request.credential_generation,
				"authorization_basis": request.seat.authorization,
				"job": job,
				"materials": materials,
				"delegation_id": delegation_id.unwrap_or(id),
				"continuation_of": request.continue_from_exchange,
				"output_prefix": request.output_prefix,
			}),
		})
		.await?;
	scope.result(&operation, 0).await
}

pub fn view(id: Uuid, state: OperationState, result: &Value) -> Value {
	let mut output = result.clone();
	if let Some(object) = output.as_object_mut() {
		object.remove("dispatch_pending");
		if object.remove("login").is_some()
			&& matches!(state, OperationState::Running | OperationState::Cancelling)
		{
			object.insert("status".into(), json!(state));
		}
		if object.remove(replay::CHECKPOINT).is_some()
			&& matches!(state, OperationState::Running | OperationState::Cancelling)
		{
			object.insert("status".into(), json!(state));
		}
		object.remove("runner_acknowledged");
		object.remove("runner_capabilities");
		object.remove(GATEWAY_KEY_OWNER);
		object.insert("operation_id".into(), json!(id));
		object.entry("status").or_insert_with(|| json!(state));
	}
	output
}

#[derive(Deserialize)]
pub(super) struct Observation {
	#[serde(default)]
	operation_id: Option<Uuid>,
	#[serde(rename = "status")]
	state: State,
	#[serde(default)]
	dispatch_fact: Option<DispatchFact>,
	#[serde(default)]
	reply: Option<Reply>,
	#[serde(default)]
	artifacts: Vec<TransferFile>,
	artifacts_error: Option<String>,
	/// What became of the job's files: `collected`, `absent` or `not_collected`.
	#[serde(default)]
	artifacts_state: Option<String>,
	/// What a finished job could not save: `session`, `profile`.
	#[serde(default)]
	write_back_failed: Vec<String>,
	/// The exit code of the harness's process, when its end was observed.
	#[serde(default)]
	exit_code: Option<i64>,
	/// The harness's permission requests still waiting for an answer.
	#[serde(default)]
	permissions: Vec<PendingPermission>,
	#[serde(default)]
	effective_profile_mode: Option<AcpProfileMode>,
	#[serde(default)]
	credential_generation: Option<u64>,
	/// The Runner had no record of the job it was asked to cancel.
	#[serde(default)]
	unknown: bool,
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

use aidash_domain::capabilities::operations::runner::{
	DispatchFact, ExchangeOutcome, JobFact as State,
};
#[derive(Deserialize)]
struct Reply {
	status: String,
	reason: Option<String>,
	resets_at_unix: Option<i64>,
	#[serde(default)]
	retry_after_secs: Option<u64>,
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

	fn outcome(&self) -> ExchangeOutcome {
		ExchangeOutcome::from_reply(&self.status, self.reason.as_deref(), self.prompt_queued)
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
		let status = self.outcome();
		let mut result = json!({"status": status, "harness": operation.input["job"]["harness"], "session": self.session,
			"external_agent": self.agent_name, "agent_version": self.agent_version, "model": self.model,
			"stop_reason": self.reason, "response": response, "response_truncated": response_truncated,
			"history_truncated": self.history_truncated, "prompt_queued": self.prompt_queued,
			"effects_may_have_occurred": status.possible_effects(self.prompt_queued),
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
		if status == ExchangeOutcome::AllowanceExhausted {
			result["allowance_resets_at"] = json!(
				self.resets_at_unix
					.and_then(|unix| chrono::DateTime::from_timestamp(unix, 0))
			);
		}
		if let Some(secs) = self.retry_after_secs {
			result["retry_after_secs"] = json!(secs);
		}
		result
	}
}

use crate::capabilities::reconciliation::state_matches;

async fn still_active(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	expected: &Snapshot,
) -> Result<bool> {
	in_scope(repository, outside, expected, move |scope, _| {
		Box::pin(async move {
			if let Some((loaded, cancelling)) =
				authorize_scope(scope, expected.id, expected.run_id).await?
			{
				Ok(state_matches(
					&loaded.operation,
					expected,
					cancelling,
					false,
				))
			} else {
				Ok(false)
			}
		})
	})
	.await
}

pub(super) async fn authorize_scope(
	scope: &mut dyn OperationReconciliationScope,
	id: Uuid,
	run_id: Uuid,
) -> Result<Option<(Loaded, bool)>> {
	let loaded = scope.load(id, run_id).await?;
	if !loaded.operation.active() {
		return Ok(None);
	}
	let cancelling = loaded.operation.cancelling(scope.limits(), &loaded.run);
	if !cancelling {
		let requested_basis = match loaded.operation.input.get("authorization_basis") {
			Some(value) if !value.is_null() => {
				serde_json::from_value::<ExternalAgentAuthorizationBasis>(value.clone())
					.map_err(|_| Error::ForbiddenBecause(ForbiddenReason::WrongScope))?
			}
			_ => ExternalAgentAuthorizationBasis::ToolDelegation,
		};
		let actual_basis = scope.external_agent_authorization_basis().await?;
		if requested_basis != actual_basis {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		match actual_basis {
			ExternalAgentAuthorizationBasis::ToolDelegation => {
				if !scope.configuration().await?.permits(TOOL) {
					return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
				}
				scope.require_builtin(TOOL).await?;
			}
			ExternalAgentAuthorizationBasis::DirectSeat { .. } => {
				scope.require_external_agent_seat().await?;
			}
		}
	}
	Ok(Some((loaded, cancelling)))
}

fn api_key_missing() -> String {
	format!(
		"Claude Code needs an active secret named '{CLAUDE_API_KEY_SECRET}' that permits api.anthropic.com. Add a personal one, or ask an administrator to add a Tenant Secret."
	)
}

/// Names the key that was refused by its owner, so a person does not go and
/// change a Tenant Secret when their own key was the one in use.
fn api_key_rejected(operation: &Snapshot) -> String {
	let key = match gateway_key_owner(&operation.result) {
		Some(SecretOwnerScope::Personal) => "the personal secret",
		Some(SecretOwnerScope::Tenant) => "the Tenant Secret",
		None => "the secret",
	};
	format!("Anthropic rejected {key} '{CLAUDE_API_KEY_SECRET}'. Update that secret and try again.")
}

enum StagingOutcome {
	Started,
	FileChanged,
}

enum ExternalAgentPlan {
	Done,
	Prepared {
		expected: Snapshot,
	},
	Active {
		expected: Snapshot,
		run_id: Uuid,
		cancelling: bool,
		declined: bool,
		permission_wait: Option<u64>,
		claude_api_key_gateway: bool,
		gateway_target:
			Option<crate::ports::capabilities::reconciliation::ExternalAgentGatewayTarget>,
		/// The key is gone, but an earlier pass may have sent the job. Only the
		/// Runner knows, so ask it instead of sending the job or giving up.
		sent_without_key: bool,
	},
}

/// Ask for a job that may have been sent. When the Runner does not know it, a
/// cancelled receipt keeps a request that is still on its way from starting it.
async fn find_or_withdraw(
	outside: &mut crate::OutsideTx,
	runner: &dyn RunnerTransport,
	path: &str,
) -> Result<Value> {
	let found = runner.request(outside, "GET", path, None).await?;
	if found["status"] != "absent" {
		return Ok(found);
	}
	runner
		.request(outside, "POST", &format!("{path}/cancel"), None)
		.await
}

pub(crate) async fn reconcile(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	snapshot: &Snapshot,
	id: Uuid,
) -> Result<()> {
	let plan = in_scope(repository, outside, snapshot, move |scope, _| {
		Box::pin(async move {
			let Some((loaded, cancelling)) = authorize_scope(scope, id, snapshot.run_id).await?
			else {
				return Ok(ExternalAgentPlan::Done);
			};
			let run = loaded.run;
			let mut operation = loaded.operation;
			let before = operation.state;
			if operation.state == OperationState::Prepared {
				if cancelling {
					settled(&mut operation, OperationState::Cancelled, true);
					persist(scope, &mut operation, before).await?;
					return Ok(ExternalAgentPlan::Done);
				}
				return Ok(ExternalAgentPlan::Prepared {
					expected: operation,
				});
			}
			let login = (!operation.result["login"].is_null())
				.then(|| serde_json::from_value::<login::Login>(operation.result["login"].clone()))
				.transpose()?;
			let login = match login {
				// Nothing of this Operation runs on the Runner while it waits.
				Some(login) if login.waiting => {
					let saved = operation.result["login"].clone();
					login.wait(scope, &mut operation, cancelling).await?;
					if operation.result["login"] != saved {
						persist(scope, &mut operation, before).await?;
					}
					return Ok(ExternalAgentPlan::Done);
				}
				login => login,
			};
			let declined = if let Some(login) = &login
				&& !cancelling
				&& let Some(request) = login.request
			{
				scope.external_agent_sign_in_declined(request).await?
			} else {
				false
			};
			let replay = if login.is_none() {
				replay::load(&operation.result)?
			} else {
				None
			};
			let claude_api_key_gateway = api_key_gateway_active(&*scope, &operation);
			let key_owner = gateway_key_owner(&operation.result);
			let mut gateway_target = None;
			let mut sent_without_key = false;
			if let Some(recovery) = &replay {
				if !recovery.submitted && !cancelling && claude_api_key_gateway {
					gateway_target =
						match scope.external_agent_claude_gateway_target(key_owner).await {
							Ok(target) => target,
							Err(ref error) if is_secret_unavailable(error) => None,
							Err(error) => return Err(error),
						};
					sent_without_key = gateway_target.is_none();
				}
			} else if login.is_none()
				&& !cancelling
				&& operation.result["dispatch_pending"] == true
				&& claude_api_key_gateway
			{
				match scope.external_agent_claude_gateway_target(key_owner).await {
					Ok(Some(target)) => {
						if key_owner.is_none() {
							operation.result[GATEWAY_KEY_OWNER] = json!(target.owner);
							persist(scope, &mut operation, before).await?;
						}
						gateway_target = Some(target);
					}
					Ok(None) => sent_without_key = true,
					Err(ref error) if is_secret_unavailable(error) => sent_without_key = true,
					Err(error) => return Err(error),
				}
			}
			Ok(ExternalAgentPlan::Active {
				permission_wait: scope.external_agent_permission_wait_seconds(),
				expected: operation,
				run_id: run.id,
				cancelling,
				declined,
				claude_api_key_gateway,
				gateway_target,
				sent_without_key,
			})
		})
	})
	.await?;

	match plan {
		ExternalAgentPlan::Done => Ok(()),
		ExternalAgentPlan::Prepared { expected } => {
			let health = runner.request(outside, "GET", JOBS_PATH, None).await?;
			if health["protocol"] != "aidash-external-agent-jobs/1" || health["verified"] != true {
				return Err(Error::upstream(
					crate::upstream::Service::Runner,
					"check External Agent runner readiness",
					"External Agent runner is not ready",
				));
			}
			let capabilities = RunnerCapabilities::from_value(&health["capabilities"]);
			let identity = runner.request(outside, "GET", "/v1/health", None).await?;
			let runner_instance = instance(&identity)?.to_owned();
			in_scope(repository, outside, snapshot, move |scope, _| {
				Box::pin(async move {
					let Some((loaded, current_cancelling)) =
						authorize_scope(scope, id, snapshot.run_id).await?
					else {
						return Ok(());
					};
					let mut operation = loaded.operation;
					if !state_matches(&operation, &expected, current_cancelling, false) {
						return Ok(());
					}
					let before = operation.state;
					operation.runner_instance = Some(runner_instance);
					operation.state = OperationState::Submitted;
					operation.result = json!({"dispatch_pending": true});
					if let Some(capabilities) = capabilities {
						operation.result["runner_capabilities"] =
							serde_json::to_value(capabilities)?;
					}
					persist(scope, &mut operation, before).await
				})
			})
			.await
		}
		ExternalAgentPlan::Active {
			expected,
			run_id,
			cancelling,
			declined,
			permission_wait,
			claude_api_key_gateway,
			gateway_target,
			sent_without_key,
		} => {
			let mut sent_without_key = sent_without_key;
			let gateway = if let Some(target) = gateway_target {
				let gateway = match repository
					.check_external_agent_claude_gateway(
						outside,
						id,
						&target.tenant,
						&target.subject,
						target.owner,
					)
					.await
				{
					Ok(()) => {
						let expected_for_token = expected.clone();
						let minted = in_scope(repository, outside, snapshot, move |scope, _| {
							Box::pin(async move {
								let Some((loaded, current_cancelling)) =
									authorize_scope(scope, id, snapshot.run_id).await?
								else {
									return Ok(None);
								};
								if !state_matches(
									&loaded.operation,
									&expected_for_token,
									current_cancelling,
									cancelling,
								) {
									return Ok(None);
								}
								Ok(Some(
									scope
										.external_agent_claude_gateway_token(id, &target)
										.await?,
								))
							})
						})
						.await?;
						// The Operation changed meanwhile: the next pass reads it again.
						let Some(gateway) = minted else {
							return Ok(());
						};
						gateway
					}
					Err(ref error) if is_secret_unavailable(error) => None,
					Err(error) => return Err(error),
				};
				// A missing key does not prove that nothing was sent.
				sent_without_key |= gateway.is_none();
				gateway
			} else {
				None
			};
			let health = runner.request(outside, "GET", "/v1/health", None).await?;
			if expected.runner_instance.as_deref() != Some(instance(&health)?) {
				return in_scope(repository, outside, snapshot, move |scope, _| {
					Box::pin(async move {
						let Some((loaded, current_cancelling)) =
							authorize_scope(scope, id, snapshot.run_id).await?
						else {
							return Ok(());
						};
						let mut operation = loaded.operation;
						if !state_matches(&operation, &expected, current_cancelling, cancelling) {
							return Ok(());
						}
						let before = operation.state;
						if !operation.result["login"].is_null() {
							serde_json::from_value::<login::Login>(
								operation.result["login"].clone(),
							)?
							.abandon(&mut *scope, &mut operation)
							.await?;
						} else if !replay::abandoned(&mut operation) {
							settled(&mut operation, OperationState::Uncertain, false);
						}
						persist(scope, &mut operation, before).await
					})
				})
				.await;
			}
			if !cancelling && !still_active(outside, repository, &expected).await? {
				return Ok(());
			}
			if !expected.result["login"].is_null() {
				let login =
					serde_json::from_value::<login::Login>(expected.result["login"].clone())?;
				return login
					.drive(
						outside, repository, runner, snapshot, &expected, cancelling, declined,
					)
					.await;
			}
			if let Some(recovery) = replay::load(&expected.result)? {
				return recovery
					.drive(
						outside,
						repository,
						runner,
						snapshot,
						&expected,
						cancelling,
						gateway,
						sent_without_key,
					)
					.await;
			}
			let path = format!("{JOBS_PATH}/{id}");
			let mut material_changed = false;
			let observed = if cancelling {
				runner
					.request(outside, "POST", &format!("{path}/cancel"), None)
					.await?
			} else if sent_without_key {
				find_or_withdraw(outside, runner, &path).await?
			} else if expected.result["dispatch_pending"] == true {
				let materials: Vec<ResolvedMaterial> = if expected.input["materials"].is_null() {
					vec![]
				} else {
					serde_json::from_value(expected.input["materials"].clone())?
				};
				let mut body =
					crate::ports::capabilities::runner::external_job(id, &expected.input);
				// Carry the actual Tenant identity into Runner allocation billing receipts
				// instead of reusing the hashed profile key (ADR 0278/0279).
				body["tenant"] = json!(snapshot.tenant);
				// Only the Runner that was asked first may run the job (#2197).
				body["instance"] = json!(expected.runner_instance);
				let has_gateway = gateway.is_some();
				let op_name = expected.input["job"]["request"]["operation"]
					.as_str()
					.unwrap_or("prompt");
				let capabilities =
					RunnerCapabilities::from_value(&expected.result["runner_capabilities"]);
				let harness = expected.input["job"]["harness"].as_str().unwrap_or("");
				let chosen_mode = capabilities.as_ref().map(|capabilities| {
					capabilities.effective_profile_mode(
						&expected.input["job"]["request"],
						has_gateway,
						harness,
					)
				});
				if let Some(capabilities) = &capabilities {
					if let Some(mode) = chosen_mode {
						body["profile_mode"] = json!(mode);
					}
					if capabilities.credential_generation
						&& let Some(generation) = expected.input["credential_generation"].as_u64()
					{
						body["credential_generation"] = json!(generation);
					}
				}
				if op_name == "prompt"
					&& let Some(wait) = permission_wait
				{
					body["job"]["permission_wait_seconds"] = json!(wait.clamp(1, 3_600));
				}
				if let Some(gateway) = gateway {
					body["job"]["gateway"] = serde_json::to_value(gateway)?;
				}
				if !materials.is_empty() {
					body["files"] =
						json!(materials.iter().map(|item| &item.file).collect::<Vec<_>>());
				}
				if capabilities.as_ref().is_some_and(|cap| cap.direct_control) {
					let prior_exchange = expected.input["continuation_of"]
						.as_str()
						.and_then(|s| Uuid::parse_str(s).ok());
					match repository
						.prepare_external_agent_direct_control(
							outside,
							snapshot,
							id,
							chosen_mode.unwrap_or(AcpProfileMode::MasterSerialized),
							&body["job"],
							&materials,
							prior_exchange,
						)
						.await
					{
						Ok(Some(control)) => body["control"] = serde_json::to_value(control)?,
						Ok(None) => {}
						Err(error) if file_changed(&error) => material_changed = true,
						Err(error) => return Err(error),
					}
				}
				if material_changed {
					// The admitted bytes are gone, so this job can no longer be sent. One
					// that an earlier pass sent already has them and goes on.
					find_or_withdraw(outside, runner, &path).await?
				} else {
					runner
						.request(outside, "POST", JOBS_PATH, Some(&body))
						.await?
				}
			} else {
				let observed = runner.request(outside, "GET", &path, None).await?;
				reattach_control_if_awaiting(
					outside, repository, runner, snapshot, &path, id, observed,
				)
				.await?
			};
			let mut observation = verify_observation(id, observed)?;
			if matches!(observation.state, State::Completed | State::Uncertain)
				&& observation.reply.is_none()
				&& let Some(payload) = repository
					.direct_control_completion(outside, snapshot, id)
					.await?
			{
				merge_direct_control_completion(&mut observation, payload)?;
			}

			// Keep the writer through the final persistence scope. A failed
			// settlement must leave the next sweep free to replay the transfer.
			let _artifact_writer;
			let mut staging_outcome = None;
			let mut artifacts_outcome = None;
			let mut sign_in_allowed = false;
			let mut refreshed_capabilities = None;

			match observation.state {
				State::AwaitingFiles => {
					if cancelling || !still_active(outside, repository, &expected).await? {
						return Ok(());
					}
					let materials = serde_json::from_value::<Vec<ResolvedMaterial>>(
						expected.input["materials"].clone(),
					)?;
					match files::upload(outside, repository, runner, snapshot, &path, &materials)
						.await
					{
						Ok(()) => {
							if !still_active(outside, repository, &expected).await? {
								return Ok(());
							}
							runner
								.request(outside, "POST", &format!("{path}/start"), None)
								.await?;
							staging_outcome = Some(StagingOutcome::Started);
						}
						Err(error) if file_changed(&error) => {
							runner
								.request(outside, "POST", &format!("{path}/cancel"), None)
								.await?;
							staging_outcome = Some(StagingOutcome::FileChanged);
						}
						Err(error) => return Err(error),
					}
				}
				State::Completed => {
					if !observation.artifacts.is_empty() && !cancelling {
						let Some(writer) = repository
							.try_acquire_external_artifact_writer(outside, id)
							.await?
						else {
							return Ok(());
						};
						_artifact_writer = writer;
						// A peer may have settled after our observation but before
						// acquisition. Reauthorize before starting at offset zero.
						if !still_active(outside, repository, &expected).await? {
							return Ok(());
						}
						artifacts_outcome = Some(
							repository
								.retain_external_artifacts(
									outside,
									snapshot,
									runner,
									id,
									&observation.artifacts,
								)
								.await,
						);
					}
					if let Some(reply) = &observation.reply {
						// A sign-in does not settle what a queued prompt already did.
						if reply.outcome() == ExchangeOutcome::AuthenticationRequired
							&& !reply.prompt_queued
							&& !claude_api_key_gateway
							&& !cancelling
						{
							let jobs_health =
								runner.request(outside, "GET", JOBS_PATH, None).await?;
							sign_in_allowed = jobs_health["sign_in"] == true;
							refreshed_capabilities =
								RunnerCapabilities::from_value(&jobs_health["capabilities"]);
						}
					}
				}
				State::Accepted | State::Starting | State::Dispatching | State::Retiring => {
					if !cancelling {
						let mut pending = observation.permissions;
						for direct in repository
							.direct_control_pending_permissions(outside, snapshot, id)
							.await?
						{
							if !pending.iter().any(|existing| existing.id == direct.id) {
								pending.push(PendingPermission {
									id: direct.id,
									kind: direct.kind,
									title: direct.title,
									locations: direct.locations,
								});
							}
						}
						if !pending.is_empty() {
							answer_permissions(
								outside, repository, runner, snapshot, &expected, cancelling,
								&path, &pending,
							)
							.await?;
						}
					}
				}
				State::Cancelled | State::Failed | State::Uncertain | State::Absent => {}
			}

			in_scope(repository, outside, snapshot, move |scope, _| {
				Box::pin(async move {
					let Some((loaded, current_cancelling)) =
						authorize_scope(scope, id, snapshot.run_id).await?
					else {
						return Ok(());
					};
					let mut operation = loaded.operation;
					if !state_matches(&operation, &expected, current_cancelling, cancelling) {
						return Ok(());
					}
					let before = operation.state;
					let key_owner = operation.result[GATEWAY_KEY_OWNER].clone();
					let ended = observation.state.settled().then(|| {
						[
							("artifacts_state", json!(observation.artifacts_state)),
							("exit_code", json!(observation.exit_code)),
						]
					});
					match observation.state {
						State::AwaitingFiles => match staging_outcome.expect("staging outcome") {
							StagingOutcome::Started => {
								operation.state = OperationState::Running;
								let mut next = json!({});
								if !operation.result["runner_capabilities"].is_null() {
									next["runner_capabilities"] =
										operation.result["runner_capabilities"].clone();
								}
								operation.result = next;
							}
							StagingOutcome::FileChanged => settle_changed_material(&mut operation),
						},
						State::Cancelled if material_changed => {
							settle_changed_material(&mut operation)
						}
						State::Completed => {
							let reply = observation.reply.ok_or_else(|| {
								Error::upstream(
									crate::upstream::Service::Runner,
									"read External Agent reply",
									"missing ACP reply",
								)
							})?;
							let prior_capabilities = RunnerCapabilities::from_value(
								&operation.result["runner_capabilities"],
							);
							let outcome = reply.outcome();
							let mut result = reply.result(&operation);
							// A session that was not saved cannot be continued: without its
							// id the next turn starts a new one.
							let session_lost = observation
								.write_back_failed
								.iter()
								.any(|what| what == "session");
							if session_lost {
								result["session"] = Value::Null;
							}
							if !observation.write_back_failed.is_empty() {
								result["write_back_failed"] = json!(observation.write_back_failed);
							}
							if let Some(mode) = observation.effective_profile_mode {
								result["effective_profile_mode"] = json!(mode);
							}
							if let Some(generation) = observation.credential_generation {
								result["credential_generation"] = json!(generation);
							}
							if let Some(retained) = artifacts_outcome {
								match retained {
									Ok(artifacts) => result["artifacts"] = artifacts,
									Err(Error::Invalid(message)) => {
										result["artifacts_error"] = json!(message)
									}
									Err(Error::Conflict(message))
										if message == "OBJECT_INTEGRITY" =>
									{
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
									.record_external_agent_history(run_id, id, reply.records)
									.await?;
							}
							let active_capabilities = refreshed_capabilities.or(prior_capabilities);
							let disconnected = matches!(
								reply.reason.as_deref(),
								Some("disconnected" | "timed_out")
							);
							let recovering = !cancelling
								&& disconnected && outcome
								== ExchangeOutcome::Uncertain
								&& replay::start(
									&mut result,
									reply.session.as_deref().filter(|_| !session_lost),
									active_capabilities.clone(),
								)?;
							let claude_api_key_gateway =
								api_key_gateway_active(&*scope, &operation);
							// Another job may have signed in since this one started. Its
							// failure says nothing about the current credentials.
							let signed_in_since = if outcome
								== ExchangeOutcome::AuthenticationRequired
								&& !claude_api_key_gateway
								&& let Some(started_with) = observation
									.credential_generation
									.or_else(|| operation.input["credential_generation"].as_u64())
							{
								let harness = serde_json::from_value::<Harness>(
									operation.input["job"]["harness"].clone(),
								)?;
								started_with
									< scope.external_agent_credential_generation(harness).await?
							} else {
								false
							};
							let mut signing_in = false;
							match outcome {
								ExchangeOutcome::AuthenticationRequired
									if claude_api_key_gateway =>
								{
									// A job that was sent with a key had that key refused.
									let missing = !reply.prompt_queued && key_owner.is_null();
									result["status"] = json!(if missing {
										"anthropic_api_key_required"
									} else {
										"anthropic_api_key_rejected"
									});
									result["message"] = json!(if missing {
										api_key_missing()
									} else {
										api_key_rejected(&operation)
									});
								}
								ExchangeOutcome::ApiKeyRejected if claude_api_key_gateway => {
									result["status"] = json!("anthropic_api_key_rejected");
									result["message"] = json!(api_key_rejected(&operation));
								}
								ExchangeOutcome::AuthenticationRequired if signed_in_since => {
									signed_in_again(&mut result, reply.prompt_queued);
								}
								ExchangeOutcome::AuthenticationRequired
									if !cancelling && sign_in_allowed =>
								{
									let harness = serde_json::from_value::<Harness>(
										operation.input["job"]["harness"].clone(),
									)?;
									let started_with =
										match observation.credential_generation.or_else(|| {
											operation.input["credential_generation"].as_u64()
										}) {
											Some(generation) => generation,
											None => {
												scope
													.external_agent_credential_generation(harness)
													.await?
											}
										};
									let login = login::Login::new(active_capabilities);
									let delegated =
										scope.external_agent_authorization_basis().await?
											== ExternalAgentAuthorizationBasis::ToolDelegation;
									match scope
										.external_agent_begin_sign_in(
											login.job_id,
											harness,
											started_with,
										)
										.await?
									{
										SignInStart::Own => {
											result["login"] = serde_json::to_value(login)?;
											signing_in = true;
										}
										SignInStart::Renewed => {
											signed_in_again(&mut result, reply.prompt_queued);
										}
										SignInStart::Busy if delegated => {
											result["login"] = serde_json::to_value(login::Login {
												waiting: true,
												..login
											})?;
											signing_in = true;
										}
										// A seat's Run waits for the hold itself. It subscribes in
										// the commit that learns of the other sign-in, so an answer
										// to that sign-in cannot fall in between.
										SignInStart::Busy => {
											scope
												.external_agent_join_sign_in(
													operation.id,
													harness,
													started_with,
												)
												.await?;
											result["sign_in_pending"] = json!(true);
											result["message"] = json!(
												"Another task is already asking for this sign-in. Try again after it completes."
											);
										}
									}
								}
								_ => {}
							}
							operation.state =
								outcome.report(signing_in, recovering, reply.prompt_queued);
							operation.result = result;
						}
						State::Cancelled if sent_without_key && !cancelling => {
							api_key_required(&mut operation);
							operation.result["runner_acknowledged"] = json!(false);
						}
						// The Runner accepted this job before and lost its record, so
						// nobody can tell what the job did or that it stopped (#2197).
						State::Cancelled
							if observation.unknown
								&& expected.result["dispatch_pending"] != true =>
						{
							settled(&mut operation, OperationState::Uncertain, false);
						}
						State::Cancelled => {
							settled(&mut operation, OperationState::Cancelled, true)
						}
						State::Failed => settled(&mut operation, OperationState::Failed, true),
						State::Uncertain => {
							let prior_capabilities = RunnerCapabilities::from_value(
								&operation.result["runner_capabilities"],
							);
							settled(&mut operation, OperationState::Uncertain, true);
							let mut session = None;
							if let Some(reply) =
								observation.reply.filter(|reply| !reply.records.is_empty())
							{
								let mut result = reply.result(&operation);
								result["status"] = json!("uncertain");
								result["effects_may_have_occurred"] = json!(true);
								result["history_truncated"] = json!(true);
								if let Some(mode) = observation.effective_profile_mode {
									result["effective_profile_mode"] = json!(mode);
								}
								if let Some(generation) = observation.credential_generation {
									result["credential_generation"] = json!(generation);
								}
								result["stop_reason"] = reply
									.records
									.iter()
									.find(|record| {
										record["source"] == "live"
											&& record["method"] == "session/prompt"
											&& record["payload"]["phase"] == "response"
											&& reply.session.as_deref().is_some_and(|session| {
												record["session_id"] == session
											}) && record["payload"]["stopReason"].is_string()
									})
									.map_or(Value::Null, |record| {
										record["payload"]["stopReason"].clone()
									});
								if !reply.prompt_queued {
									result["prompt_queued"] = Value::Null;
								}
								session = reply.session;
								scope
									.record_external_agent_history(run_id, id, reply.records)
									.await?;
								operation.result = result;
							}
							let known = session
								.as_deref()
								.or_else(|| operation.input["job"]["request"]["session"].as_str());
							if !cancelling
								&& replay::start(&mut operation.result, known, prior_capabilities)?
							{
								operation.state = OperationState::Running;
								operation.result["status"] = json!("uncertain");
							}
						}
						State::Absent => settled(&mut operation, OperationState::Uncertain, false),
						State::Accepted
						| State::Starting
						| State::Dispatching
						| State::Retiring => {
							operation.state = if cancelling {
								OperationState::Cancelling
							} else {
								OperationState::Running
							};
							let mut next = json!({});
							if !operation.result["runner_capabilities"].is_null() {
								next["runner_capabilities"] =
									operation.result["runner_capabilities"].clone();
							}
							operation.result = next;
						}
					}
					if !key_owner.is_null() {
						operation.result[GATEWAY_KEY_OWNER] = key_owner;
					}
					if operation.result["login"]["waiting"] == true {
						// Subscribe in the commit that saves the wait.
						serde_json::from_value::<login::Login>(operation.result["login"].clone())?
							.wait(&mut *scope, &mut operation, false)
							.await?;
					}
					// A person who settles the turn sees whether it left files behind.
					for (name, value) in ended.into_iter().flatten() {
						if !value.is_null() {
							operation.result[name] = value;
						}
					}
					if observation.state.settled()
						&& !matches!(
							operation.state,
							OperationState::Running | OperationState::Cancelling
						) {
						scope
							.schedule_direct_control_cleanup(&operation, id)
							.await?;
					}
					persist(scope, &mut operation, before).await
				})
			})
			.await?;
			if observation.state.settled()
				&& let Err(error) = repository
					.direct_control_finish(outside, snapshot, id)
					.await
			{
				tracing::warn!(
					operation_id = %id,
					?error,
					"ACP direct-control cleanup deferred to durable retry queue"
				);
			}
			Ok(())
		}
	}
}

/// Answer each permission request the harness is waiting on, as the person's
/// Approval Mode and Approval Rules decide it. A request still waiting for the
/// person is asked again on the next pass; the harness rejects it itself when
/// it waits too long, when the job stops or when this server is unreachable.
#[allow(clippy::too_many_arguments)]
async fn answer_permissions(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	snapshot: &Snapshot,
	expected: &Snapshot,
	expected_cancelling: bool,
	path: &str,
	pending: &[PendingPermission],
) -> Result<()> {
	let harness = expected.input["job"]["harness"]
		.as_str()
		.unwrap_or("external_agent")
		.to_owned();
	for item in pending {
		let request = ExternalAgentPermission {
			job: expected.id,
			request: item.id.clone(),
			harness: harness.clone(),
			kind: item.kind.clone(),
			title: item.title.clone(),
			locations: item.locations.clone(),
			action: aidash_domain::external_agent::permission::action_of(item.kind.as_deref()),
		};
		let verdict = in_scope(repository, outside, snapshot, move |scope, _| {
			Box::pin(async move {
				let Some((loaded, current_cancelling)) =
					authorize_scope(scope, expected.id, snapshot.run_id).await?
				else {
					return Ok(None);
				};
				if !state_matches(
					&loaded.operation,
					expected,
					current_cancelling,
					expected_cancelling,
				) {
					return Ok(None);
				}
				let verdict = match scope.external_agent_permission(request).await {
					Ok(verdict) => verdict,
					// Authority is gone or the Run ended: nothing is allowed.
					Err(Error::ForbiddenBecause(_) | Error::Conflict(_)) => {
						PermissionVerdict::Reject
					}
					Err(error) => return Err(error),
				};
				Ok(Some(verdict))
			})
		})
		.await?;
		let Some(verdict) = verdict else {
			return Ok(());
		};
		let (answer, answer_str) = match verdict {
			PermissionVerdict::Allow => (permission::Answer::AllowOnce, "allow_once"),
			PermissionVerdict::Reject => (permission::Answer::RejectOnce, "reject_once"),
			PermissionVerdict::Pending => continue,
		};
		if repository
			.direct_control_answer_permission(outside, snapshot, expected.id, &item.id, answer_str)
			.await?
		{
			continue;
		}
		match runner
			.request(
				outside,
				"POST",
				&format!("{path}/permissions/{}", item.id),
				Some(&json!({"answer": answer})),
			)
			.await
		{
			Ok(_) => {}
			// Answered or closed meanwhile: the harness already has its answer.
			Err(error) if error.runner_code() == Some(&Code::OperationConflict) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(())
}

pub(super) async fn persist(
	scope: &mut dyn OperationReconciliationScope,
	operation: &mut Snapshot,
	previous: OperationState,
) -> Result<()> {
	operation.state = previous.observed(operation.state, false)?;
	scope.persist(operation).await?;
	if previous != operation.state {
		scope
			.event(json!({"operation_id": operation.id, "status": operation.state, "kind": TOOL}))
			.await?;
	}
	Ok(())
}

/// Another job signed in after this one started, so the account is ready again.
fn signed_in_again(result: &mut Value, prompt_queued: bool) {
	result["retry_after_sign_in"] = json!(!prompt_queued);
	result["message"] = json!(if prompt_queued {
		"The account signed in again after this work started. The earlier prompt was queued. Check its outcome before sending the same work again."
	} else {
		"The account signed in again after this work started. The earlier prompt did not reach the adapter. You can send the authorized delegation again."
	});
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
	let mut observed: Observation = serde_json::from_value(value).map_err(|_| {
		Error::upstream(
			crate::upstream::Service::Runner,
			"read External Agent runner observation",
			"invalid External Agent runner response",
		)
	})?;
	if let Some(fact) = observed.dispatch_fact {
		observed.state = fact.observation();
	}
	if !matches!(observed.state, State::Absent) && observed.operation_id != Some(id) {
		return Err(Error::upstream(
			crate::upstream::Service::Runner,
			"read External Agent runner observation",
			"External Agent runner operation changed",
		));
	}
	Ok(observed)
}

pub(super) async fn reattach_control_if_awaiting(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	snapshot: &Snapshot,
	path: &str,
	job_id: Uuid,
	observed: Value,
) -> Result<Value> {
	if observed["status"] == "accepted"
		&& observed["awaiting_control"] == true
		&& let Some(control) = repository
			.reattach_external_agent_direct_control(outside, snapshot, job_id)
			.await?
	{
		let body = serde_json::to_value(control)?;
		return runner
			.request(outside, "POST", &format!("{path}/control"), Some(&body))
			.await;
	}
	Ok(observed)
}

pub(super) fn merge_direct_control_completion(
	observation: &mut Observation,
	payload: Value,
) -> Result<()> {
	let was_uncertain = matches!(observation.state, State::Uncertain);
	if observation.reply.is_none() && payload["reply"].is_object() {
		observation.reply = Some(serde_json::from_value(payload["reply"].clone()).map_err(
			|_| {
				Error::upstream(
					crate::upstream::Service::Runner,
					"read External Agent direct control completion",
					"invalid ACP completion reply",
				)
			},
		)?);
	}
	if observation.artifacts.is_empty() && payload["artifacts"].is_array() {
		observation.artifacts =
			serde_json::from_value(payload["artifacts"].clone()).unwrap_or_default();
	}
	if observation.artifacts_state.is_none() {
		observation.artifacts_state = payload["artifacts_state"].as_str().map(str::to_owned);
	}
	if payload["write_back_failed"].is_array() {
		observation.write_back_failed =
			serde_json::from_value(payload["write_back_failed"].clone()).unwrap_or_default();
	}
	if observation.exit_code.is_none() {
		observation.exit_code = payload["exit_code"].as_i64();
	}
	// A durable `/complete` commit proves the Pod finished and staged its
	// outputs before the Runner restarted; promote `Uncertain` so callers
	// retain committed artifacts through the `Completed` path instead of
	// discarding them in `direct_control_finish`.
	if was_uncertain && observation.reply.is_some() {
		observation.state = State::Completed;
	}
	Ok(())
}

/// The job never ran: a file it was admitted with no longer holds the same bytes.
fn settle_changed_material(operation: &mut Snapshot) {
	settled(operation, OperationState::Failed, true);
	operation.result["error"] = json!("FILE_CHANGED");
	operation.result[CAUSE] = json!(MATERIAL_CHANGED);
}

fn settled(operation: &mut Snapshot, status: OperationState, confirmed: bool) {
	operation.state = status;
	operation.result = json!({"termination_confirmed": confirmed, "runner_acknowledged": !confirmed || operation.runner_instance.is_none(),
		"effects_may_have_occurred": status == OperationState::Uncertain});
	// The Runner proves that a cancelled or failed job never ran its prompt.
	if status != OperationState::Uncertain {
		operation.result["prompt_queued"] = json!(false);
	}
}

pub(super) fn api_key_gateway_active(
	scope: &dyn OperationReconciliationScope,
	operation: &Snapshot,
) -> bool {
	serde_json::from_value::<Harness>(operation.input["job"]["harness"].clone()).ok()
		== Some(Harness::ClaudeCode)
		&& scope.external_agent_claude_auth_mode() == ClaudeAuthMode::ApiKeyGateway
}

/// The source differs from the bytes the job was given: found while reading it,
/// or by the Runner on a repeated chunk.
fn file_changed(error: &Error) -> bool {
	matches!(error, Error::Conflict(message) if message == "FILE_CHANGED")
		|| error.runner_code() == Some(&Code::InputChanged)
}

pub(super) fn is_secret_unavailable(error: &Error) -> bool {
	matches!(error, Error::Invalid(message) if message == UNAVAILABLE)
		|| crate::tenant_secrets::personal_error_value(error).is_some()
}

fn api_key_required(operation: &mut Snapshot) {
	operation.state = OperationState::Failed;
	operation.result = json!({
		"status": "anthropic_api_key_required",
		"harness": operation.input["job"]["harness"],
		"termination_confirmed": true,
		"runner_acknowledged": true,
		"effects_may_have_occurred": false,
		"prompt_queued": false,
		"message": "Claude Code requires an active Tenant Secret named 'anthropic_api_key' permitting api.anthropic.com.",
	});
}

/// Cancel a job whose authority was withdrawn. `accepted` says that the Runner
/// took the job before, so an answer without its record proves no stop.
pub async fn cancel(
	outside: &mut crate::OutsideTx,
	transport: &dyn RunnerTransport,
	id: Uuid,
	digest: &str,
	runner_instance: &str,
	accepted: bool,
) -> Result<(Value, Vec<Value>)> {
	let before = transport
		.request(outside, "GET", "/v1/health", None)
		.await?;
	if instance(&before)? != runner_instance {
		return Err(Error::Conflict("External Agent runner changed".into()));
	}
	let reply = transport
		.request(outside, "POST", &format!("{JOBS_PATH}/{id}/cancel"), None)
		.await?;
	let after = transport
		.request(outside, "GET", "/v1/health", None)
		.await?;
	if instance(&after)? != runner_instance {
		return Err(Error::Conflict("External Agent runner changed".into()));
	}
	let observed = verify_observation(id, reply)?;
	let lost = accepted && observed.unknown;
	let (status, termination_confirmed, executed) = observed.state.stop_receipt(lost);
	Ok((
		json!({"operation_id":id,"digest":digest,"status":status,
			"termination_confirmed":termination_confirmed,
			"executed":executed,
			"history_truncated":observed.reply.as_ref().is_some_and(|reply| reply.history_truncated)}),
		observed.reply.map_or_else(Vec::new, |reply| reply.records),
	))
}

pub(crate) fn runner_acknowledgement(id: Uuid) -> String {
	format!("{JOBS_PATH}/{id}/ack")
}

async fn acknowledge(
	outside: &mut crate::OutsideTx,
	runner: &dyn RunnerTransport,
	job: Uuid,
) -> Result<()> {
	let reply = runner
		.request(outside, "POST", &runner_acknowledgement(job), None)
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
		.find(|v| v["scenario"] == "external_agent_job")
		.unwrap();
	let observation: Observation = serde_json::from_str(case["wire"].as_str().unwrap()).unwrap();
	assert!(matches!(observation.state, State::Accepted));
	assert_eq!(observation.operation_id, Some(Uuid::from_u128(14)));
}

#[test]
fn uncertain_observation_with_committed_completion_promotes_to_completed() {
	let op_id = Uuid::from_u128(42);
	let file_id = Uuid::from_u128(7);
	let digest = "a".repeat(64);
	let mut observation: Observation = serde_json::from_value(json!({
		"operation_id": op_id,
		"status": "uncertain"
	}))
	.unwrap();
	let payload = json!({
		"reply": {
			"status": "completed",
			"prompt_queued": true,
			"history_truncated": false,
			"records": []
		},
		"artifacts": [{
			"id": file_id,
			"path": "out.txt",
			"size": 12,
			"digest": digest
		}],
		"artifacts_state": "collected",
		"exit_code": 0
	});
	merge_direct_control_completion(&mut observation, payload).unwrap();
	assert!(matches!(observation.state, State::Completed));
	assert!(observation.reply.is_some());
	assert_eq!(observation.artifacts.len(), 1);
	assert_eq!(observation.artifacts[0].id, file_id);
	assert_eq!(observation.artifacts_state.as_deref(), Some("collected"));
	assert_eq!(observation.exit_code, Some(0));
	assert!(observation.write_back_failed.is_empty());

	merge_direct_control_completion(
		&mut observation,
		json!({"write_back_failed": ["session", "profile"]}),
	)
	.unwrap();
	assert_eq!(observation.write_back_failed, ["session", "profile"]);

	// Without a committed reply, `Uncertain` must stay `Uncertain`.
	let mut empty_obs: Observation = serde_json::from_value(json!({
		"operation_id": op_id,
		"status": "uncertain"
	}))
	.unwrap();
	merge_direct_control_completion(&mut empty_obs, json!({})).unwrap();
	assert!(matches!(empty_obs.state, State::Uncertain));
}
