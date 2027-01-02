//! Isolated Script examples and Workspace-bound Script invocations on the Runner.
use crate::runner::{PodLease, RunnerHttp, RunnerRefusal};
use aidash_application::{
	Error, OutsideTx, Result,
	ports::tools::{SessionScope, TrialPlace},
	script_tools::{ScriptCaller, ScriptFailure, ScriptRun, ScriptRunner, ScriptVersion},
};
use aidash_domain::{ForbiddenReason, tool::script::ScriptLanguage};
use aidash_runner_protocol::{
	EgressCredential,
	script::{self as wire, ScriptReceipt, ScriptStatus},
};
use async_trait::async_trait;
use serde_json::Value;
use std::{num::NonZeroU32, sync::Arc, time::Duration};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptAction {
	Start,
	Observe,
	Renew,
	Stop,
}

/// Recheck the reservation, enabled version, caller and current Pod generation.
/// Only a new start with declared effects can receive an Egress credential.
/// Cleanup authority must survive removal of the right to start new work.
#[async_trait]
pub trait ScriptAccess: Send + Sync {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
		action: ScriptAction,
	) -> Result<(PodLease, Option<EgressCredential>)>;
}

pub struct ScriptSandbox {
	pub runner: Arc<RunnerHttp>,
	pub access: Arc<dyn ScriptAccess>,
	pub example_seconds: NonZeroU32,
}

fn program(version: &ScriptVersion) -> wire::ScriptProgram {
	let config = &version.config;
	wire::ScriptProgram {
		language: match config.language {
			ScriptLanguage::Python => wire::ScriptRunLanguage::Python,
			ScriptLanguage::TypeScript => wire::ScriptRunLanguage::TypeScript,
			ScriptLanguage::Shell => wire::ScriptRunLanguage::Shell,
		},
		source: config.source.clone(),
		effects: config
			.declared_effects
			.iter()
			.map(ToString::to_string)
			.collect(),
		bundled_app: false,
		image: config.image.clone(),
		artifacts: version.artifacts.clone(),
	}
}

fn stop_request(operation_id: Uuid, run_id: Uuid) -> wire::ScriptStop {
	wire::ScriptStop {
		operation_id,
		scratch_space_id: run_id,
		run_id,
	}
}

impl ScriptSandbox {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
		action: ScriptAction,
	) -> Result<(PodLease, Option<EgressCredential>)> {
		let call = request.call;
		let scope = match call.caller {
			ScriptCaller::Run(auth) => SessionScope::Run(auth),
			ScriptCaller::Person(_) | ScriptCaller::Duty(_) => SessionScope::Trial {
				place: TrialPlace::Workspace(call.workspace_id),
				id: request.operation_id,
			},
		};
		if request.operation_id.is_nil()
			|| scope.place() != TrialPlace::Workspace(call.workspace_id)
			|| request.version.id != call.script_tool_id
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		let (lease, credential) = self.access.admit(outside, request, action).await?;
		let requires_proxy =
			action == ScriptAction::Start && !request.version.config.declared_effects.is_empty();
		if lease.scope != scope
			|| credential.is_some() != requires_proxy
			|| credential.as_ref().is_some_and(|token| token.0.is_empty())
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok((lease, credential))
	}

	// A lost reply cannot authorize a second start. v3 exposes the journal via
	// commands/result and returns the final Script receipt from scripts/stop.
	async fn observe(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
	) -> Result<ScriptReceipt> {
		let (lease, _) = self.admit(outside, request, ScriptAction::Observe).await?;
		let pod = self.runner.pod(&lease);
		let operation_id = request.operation_id;
		let result = pod.result(outside, &operation_id.to_string()).await?;
		let run = pod.run_id().to_string();
		if result.operation_id != operation_id.to_string()
			|| result.scratch_space_id.as_ref() != Some(&run)
			|| result.run_id.as_ref() != Some(&run)
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		match result.status.as_str() {
			"running" | "waiting" | "queued" | "stopping" | "starting" => {
				if matches!(lease.scope, SessionScope::Trial { .. })
					&& let Ok((renew_lease, _)) =
						self.admit(outside, request, ScriptAction::Renew).await
					&& let Err(error) = self.runner.pod(&renew_lease).renew(outside).await
					&& !RunnerRefusal::of(&error).is_some_and(|r| {
						matches!(
							r.code,
							aidash_runner_protocol::ExecutionPodErrorCode::PodSuspended
								| aidash_runner_protocol::ExecutionPodErrorCode::PodDiscarded
						)
					}) {
					return Err(error);
				}
				Ok(ScriptReceipt {
					operation_id,
					status: ScriptStatus::Running,
					ok: false,
					output: None,
					error: None,
					image_digest: None,
					termination_confirmed: false,
				})
			}
			"completed" | "failed" | "stopped" | "timed_out" | "cancelled" | "refused"
			| "interrupted" => self.stop(outside, request).await,
			_ => Err(Error::Conflict(
				"Runner reported an unknown Script state".into(),
			)),
		}
	}
}

#[async_trait]
impl ScriptRunner for ScriptSandbox {
	async fn example(
		&self,
		outside: &mut OutsideTx,
		operation_id: Uuid,
		version: &ScriptVersion,
		input: &Value,
	) -> Result<ScriptReceipt> {
		let body = serde_json::to_value(wire::ScriptTest {
			profile: wire::ScriptTestProfile::ScriptExample,
			operation_id,
			usage_tenant: version.tenant_id.to_string(),
			program: program(version),
			input: input.clone(),
			mock_models: Default::default(),
			seconds: self.example_seconds,
		})?;
		let limit = Duration::from_secs(u64::from(self.example_seconds.get()) + 60);
		outside
			.deadline(limit)
			.run(async {
				loop {
					let value = self
						.runner
						.request(outside, "POST", wire::TEST_PATH, Some(&body))
						.await?;
					let receipt: ScriptReceipt = serde_json::from_value(value)?;
					receipt
						.check(operation_id)
						.map_err(|reason| Error::Invalid(reason.into()))?;
					if receipt.status != ScriptStatus::Running {
						return Ok(receipt);
					}
					tokio::time::sleep(Duration::from_secs(1)).await;
				}
			})
			.await
			.map_err(|_| Error::Conflict("Runner Script example timed out".into()))?
	}

	async fn start_or_poll(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
	) -> std::result::Result<ScriptReceipt, ScriptFailure> {
		if request.resumed {
			return self
				.observe(outside, request)
				.await
				.map_err(ScriptFailure::Transport);
		}
		let (lease, proxy_credential) = self
			.admit(outside, request, ScriptAction::Start)
			.await
			.map_err(ScriptFailure::Transport)?;
		let run_id = lease.scope.id();
		let body = wire::ScriptRun {
			profile: wire::ScriptRunProfile::ScriptTool,
			operation_id: request.operation_id,
			scratch_space_id: run_id,
			run_id,
			node: request.call.workspace_id.to_string(),
			program: program(request.version),
			input: request.call.input.clone(),
			proxy_credential,
			private_files: true,
			seconds: request.seconds,
		};
		self.runner
			.pod(&lease)
			.script_run(outside, &body)
			.await
			.map_err(|error| {
				if let Some(refusal) = RunnerRefusal::before_dispatch(&error) {
					ScriptFailure::Remote {
						status: refusal.status,
						message: refusal.code.to_string(),
					}
				} else {
					ScriptFailure::Transport(error)
				}
			})
	}

	async fn stop(
		&self,
		outside: &mut OutsideTx,
		request: &ScriptRun<'_>,
	) -> Result<ScriptReceipt> {
		let (lease, _) = self.admit(outside, request, ScriptAction::Stop).await?;
		self.runner
			.pod(&lease)
			.script_stop(
				outside,
				&stop_request(request.operation_id, lease.scope.id()),
			)
			.await
	}
}
