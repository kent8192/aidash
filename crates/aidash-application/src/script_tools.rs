//! Script tools of the Tenant Registry. All code, including examples, runs on the isolated Runner.
//! The application owns retry classification and durable admission.
use crate::{Error, OutsideTx, Result};
use aidash_domain::{
	ForbiddenReason, RunAuthority, TenantAccess, TenantId, WorkspaceId,
	ids::{DutyId, IdentityId},
	registry::{bindings::QualifiedRef, rules::digest},
	tool::script::{DeclaredEffect, ScriptToolConfig},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{num::NonZeroU32, time::Duration};
use tokio::time::Instant;
use uuid::Uuid;

pub use aidash_runner_protocol::script::{ScriptArtifact, ScriptReceipt, ScriptStatus};

const GRACE: Duration = Duration::from_secs(60);
const LOST_ANSWERS: u32 = 5;
const RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum ScriptFailure {
	/// A definitive rejection of this request by the Runner, before starting it.
	#[error("Runner status {status}: {message}")]
	Remote { status: u16, message: String },
	/// A lost reply or any ambiguous response, including a protocol mismatch.
	#[error("Runner transport: {0}")]
	Transport(Error),
}

/// How one command ended, as far as the Runner's answers show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptOutcome {
	/// The script ended and none of its processes is left.
	Ended(ScriptReceipt),
	/// The Runner refused the request, so no script started.
	Refused(String),
	/// The script may have run, and may still be running.
	Unknown(String),
}

/// Refuses a receipt that names another operation or contradicts itself.
fn checked(receipt: ScriptReceipt, operation: Uuid) -> std::result::Result<ScriptReceipt, String> {
	match receipt.check(operation) {
		Ok(()) => Ok(receipt),
		Err(reason) => Err(format!("the Runner's receipt was refused: {reason}")),
	}
}

/// One Script command on the Runner. Each request borrows the caller's
/// [`OutsideTx`] until it is answered.
#[async_trait]
trait Command: Send + Sync {
	/// Starts the command, or asks how it is doing.
	async fn ask(
		&self,
		outside: &mut OutsideTx,
		resumed: bool,
	) -> std::result::Result<ScriptReceipt, ScriptFailure>;
	/// The receipt of a confirmed stop.
	async fn stop(&self, outside: &mut OutsideTx) -> Option<ScriptReceipt>;
}

async fn follow(
	outside: &mut OutsideTx,
	operation: Uuid,
	limit: Duration,
	resumed: bool,
	command: &dyn Command,
) -> ScriptOutcome {
	let deadline = Instant::now() + limit;
	// Whether the Runner may have taken a request, answered or not.
	let mut taken = resumed;
	let mut lost = 0;
	let reason = loop {
		match command.ask(outside, taken).await {
			Ok(receipt) => {
				taken = true;
				lost = 0;
				match checked(receipt, operation) {
					Ok(receipt) if receipt.status != ScriptStatus::Running => {
						return ScriptOutcome::Ended(receipt);
					}
					Ok(_) => {}
					Err(reason) => break reason,
				}
			}
			Err(error @ ScriptFailure::Remote { .. }) => {
				if !taken
					&& matches!(
						error,
						ScriptFailure::Remote {
							status: 400..=499,
							..
						}
					) {
					return ScriptOutcome::Refused(error.to_string());
				}
				break error.to_string();
			}
			Err(ScriptFailure::Transport(error)) => {
				taken = true;
				lost += 1;
				if lost >= LOST_ANSWERS {
					break error.to_string();
				}
			}
		}
		if Instant::now() >= deadline {
			break "the Runner did not report the script's end in time".into();
		}
		tokio::time::sleep(RETRY).await;
	};
	// The end is not known yet. A confirmed stop settles it; anything else stays unknown.
	match command.stop(outside).await {
		Some(receipt)
			if receipt.check(operation).is_ok() && receipt.status != ScriptStatus::Running =>
		{
			ScriptOutcome::Ended(receipt)
		}
		_ => ScriptOutcome::Unknown(reason),
	}
}

/// The caller of script_calls. Duty polling and filtering never acquire a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptCaller {
	Person(IdentityId),
	Run(RunAuthority),
	Duty(DutyId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptCall {
	pub workspace_id: WorkspaceId,
	pub caller: ScriptCaller,
	pub script_tool_id: Uuid,
	pub idempotency_key: String,
	pub input: Value,
}

impl ScriptCall {
	pub fn duty(
		workspace_id: WorkspaceId,
		duty_id: DutyId,
		script_tool_id: Uuid,
		idempotency_key: String,
		input: Value,
	) -> Self {
		Self {
			workspace_id,
			caller: ScriptCaller::Duty(duty_id),
			script_tool_id,
			idempotency_key,
			input,
		}
	}

	/// A generation change fences execution but never changes the logical call.
	pub fn request_sha256(&self) -> Result<String> {
		if self.idempotency_key.trim().is_empty() {
			return Err(Error::Invalid("missing Script call key".into()));
		}
		let actor = match self.caller {
			ScriptCaller::Person(person) => json!({"identity_id":person}),
			ScriptCaller::Duty(duty) => json!({"duty_id":duty}),
			ScriptCaller::Run(authority) if authority.workspace_id == self.workspace_id => {
				json!({"run_id":authority.run_id})
			}
			ScriptCaller::Run(_) => {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
		};
		Ok(digest(
			&json!({"workspace_id":self.workspace_id,"script_tool_id":self.script_tool_id,"caller":actor,"input":self.input}),
		))
	}
}

/// One dependency file of a Script tool, checked against its pin and read but
/// not extracted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPackage {
	pub filename: String,
	pub bytes: Vec<u8>,
	/// Every path inside the archive.
	pub entries: Vec<String>,
	/// A file in it is native code by its first bytes.
	pub native: bool,
}

/// Fetches the exact file a Script tool dependency pins (#1657 d5).
#[async_trait]
pub trait ScriptPackages: Send + Sync {
	/// Refuses a file that is larger than `limit` or does not match its pin.
	async fn fetch(
		&self,
		dependency: &aidash_domain::tool::script::ScriptDependency,
		limit: usize,
	) -> Result<ScriptPackage>;
}

/// One exact registered Script version with its verified dependency files.
#[derive(Debug, Clone)]
pub struct ScriptVersion {
	pub tenant_id: TenantId,
	pub id: Uuid,
	pub reference: QualifiedRef,
	/// What it is for, in the words of whoever registered it.
	pub description: String,
	pub config: ScriptToolConfig,
	pub artifacts: Vec<ScriptArtifact>,
}

impl ScriptVersion {
	fn validate(&self) -> Result<()> {
		use base64::Engine as _;
		self.reference.validate()?;
		self.config.validate()?;
		let mut seen = std::collections::BTreeSet::new();
		let mut remaining = 16usize * 1024 * 1024;
		for artifact in &self.artifacts {
			let conflict = || {
				Error::Conflict("Script dependency does not match its registered version".into())
			};
			let pinned = self
				.config
				.dependencies
				.iter()
				.find(|d| {
					d.ecosystem == artifact.ecosystem
						&& d.name == artifact.name
						&& d.version == artifact.version
				})
				.ok_or_else(conflict)?;
			remaining = remaining
				.checked_sub(artifact.size.try_into().map_err(|_| conflict())?)
				.ok_or_else(conflict)?;
			if !seen.insert((&artifact.ecosystem, &artifact.name))
				|| artifact.filename.is_empty()
				|| artifact.filename.contains(['/', '\\', '\0'])
				|| artifact.data.len() as u64 != artifact.size.div_ceil(3) * 4
			{
				return Err(conflict());
			}
			let bytes = base64::engine::general_purpose::STANDARD
				.decode(&artifact.data)
				.map_err(|_| conflict())?;
			if artifact.size != bytes.len() as u64
				|| aidash_domain::digest::raw_hex_sha256(&bytes) != artifact.digest
				|| pinned.sha256.as_ref().is_some_and(|sha| {
					!sha.trim_start_matches("sha256:")
						.eq_ignore_ascii_case(&artifact.digest)
				}) {
				return Err(conflict());
			}
		}
		Ok(())
	}

	/// `tenant` is the one of the calling Workspace. The gateway must additionally recheck the
	/// active command, current Workspace authority and any applicable Connection and exact consent.
	pub fn require_effect(&self, tenant: TenantId, effect: &DeclaredEffect) -> Result<()> {
		if self.tenant_id != tenant {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if !self.config.declared_effects.contains(effect) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		Ok(())
	}
}

pub enum ScriptAdmission {
	Execute {
		operation_id: Uuid,
		resumed: bool,
		seconds: NonZeroU32,
	},
	Settled(ScriptOutcome),
}

/// Implement each method in its own short transaction: `save` and `list` in the scope of the
/// Tenant, the others in that of the calling Workspace.
#[async_trait]
pub trait ScriptRepository: Send + Sync {
	async fn save(&self, by: TenantAccess, version: &ScriptVersion) -> Result<()>;
	/// Every enabled version, without the files of its dependencies.
	async fn list(&self, by: TenantAccess) -> Result<Vec<ScriptVersion>>;
	/// Recheck the caller's membership, execution authority or active Duty and
	/// the enabled script version before serving it from the Registry of the
	/// Workspace's own Tenant, which comes with it.
	async fn version(&self, call: &ScriptCall) -> Result<(TenantId, ScriptVersion)>;
	/// Reserve exactly one script_calls row for (Workspace, script, key).
	/// Serialize racing repeats, reject different digests and return an ended
	/// result unchanged. A recovered operation retains its original ID.
	async fn reserve(&self, call: &ScriptCall, request_sha256: &str) -> Result<ScriptAdmission>;
	/// Compare and set a running call only. If another Worker already settled
	/// it, return that ending. Record uncertain delivery without retrying.
	async fn settle(
		&self,
		call: &ScriptCall,
		operation_id: Uuid,
		outcome: ScriptOutcome,
	) -> Result<ScriptOutcome>;
}

#[async_trait]
pub trait ScriptRunner: Send + Sync {
	/// Disposable environment without network access.
	async fn example(
		&self,
		outside: &mut OutsideTx,
		operation_id: Uuid,
		version: &ScriptVersion,
		input: &Value,
	) -> Result<ScriptReceipt>;
	/// The Runner keys by operation_id. A resumed command only queries an
	/// existing operation, never launching another after the loss of a Pod.
	async fn start_or_poll(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
	) -> std::result::Result<ScriptReceipt, ScriptFailure>;
	async fn stop(&self, outside: &mut OutsideTx, request: &ScriptRun<'_>)
	-> Result<ScriptReceipt>;
}

/// Save only when each registered example produced the promised result.
pub async fn register(
	outside: &mut OutsideTx,
	repo: &dyn ScriptRepository,
	runner: &dyn ScriptRunner,
	by: TenantAccess,
	version: &ScriptVersion,
) -> Result<()> {
	by.require_administrator(version.tenant_id)?;
	version.validate()?;
	for example in &version.config.examples {
		let operation = Uuid::now_v7();
		let receipt = runner
			.example(outside, operation, version, &example.input)
			.await?;
		receipt
			.check(operation)
			.map_err(|reason| Error::Invalid(reason.into()))?;
		if !matches!(
			receipt.status,
			ScriptStatus::Completed | ScriptStatus::Failed
		) || example.expected_output != receipt.output
			|| example.expected_error != receipt.error
		{
			return Err(Error::Invalid(format!(
				"Script example failed: {}",
				example.name
			)));
		}
	}
	repo.save(by, version).await
}

pub struct ScriptRun<'a> {
	pub operation_id: Uuid,
	pub call: &'a ScriptCall,
	pub version: &'a ScriptVersion,
	pub seconds: NonZeroU32,
	pub resumed: bool,
}

struct RunnerCommand<'a> {
	runner: &'a dyn ScriptRunner,
	request: ScriptRun<'a>,
}

#[async_trait]
impl Command for RunnerCommand<'_> {
	async fn ask(
		&self,
		outside: &mut OutsideTx,
		resumed: bool,
	) -> std::result::Result<ScriptReceipt, ScriptFailure> {
		self.runner
			.start_or_poll(
				outside,
				&ScriptRun {
					resumed,
					..self.request
				},
			)
			.await
	}
	async fn stop(&self, outside: &mut OutsideTx) -> Option<ScriptReceipt> {
		self.runner.stop(outside, &self.request).await.ok()
	}
}

pub async fn invoke(
	outside: &mut OutsideTx,
	store: &dyn ScriptRepository,
	runner: &dyn ScriptRunner,
	call: &ScriptCall,
) -> Result<ScriptOutcome> {
	let request_sha256 = call.request_sha256()?;
	let (tenant, version) = store.version(call).await?;
	if version.tenant_id != tenant || version.id != call.script_tool_id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	version.validate()?;
	let config = &version.config;
	let input = jsonschema::validator_for(&config.input_schema)
		.map_err(|error| Error::Invalid(error.to_string()))?;
	let output = jsonschema::validator_for(&config.output_schema)
		.map_err(|error| Error::Invalid(error.to_string()))?;
	if !input.is_valid(&call.input) {
		return Err(Error::Invalid(
			"input does not match the Script schema".into(),
		));
	}
	let (operation_id, resumed, seconds) = match store.reserve(call, &request_sha256).await? {
		ScriptAdmission::Settled(outcome) => return Ok(outcome),
		ScriptAdmission::Execute {
			operation_id,
			resumed,
			seconds,
		} => (operation_id, resumed, seconds),
	};
	let command = RunnerCommand {
		runner,
		request: ScriptRun {
			operation_id,
			call,
			version: &version,
			seconds,
			resumed,
		},
	};
	let limit = Duration::from_secs(seconds.get().into()) + GRACE;
	let mut outcome = follow(outside, operation_id, limit, resumed, &command).await;
	if let ScriptOutcome::Ended(receipt) = &mut outcome
		&& let Some(value) = &receipt.output
		&& (serde_json::to_vec(value)?.len() > aidash_domain::duties::scripts::MAX_OUTPUT_BYTES
			|| !output.is_valid(value))
	{
		receipt.status = ScriptStatus::Failed;
		receipt.output = None;
		receipt.error =
			Some("Script output exceeds its limit or violates the output schema".into());
		receipt.ok = false;
	}
	store.settle(call, operation_id, outcome).await
}

#[cfg(test)]
mod tests;
