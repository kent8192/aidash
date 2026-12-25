//! Running Script tools on the isolated Runner (#1657, ADR 0249). No script of a
//! Tenant ever runs in the server process: example tests go to
//! [`script::TEST_PATH`] and calls to the Run's own Task Pod.
use crate::ports::capabilities::{
	execution_pod::{ExecutionPodError, ExecutionPodErrorCode, ExecutionPodRuntime, PodOutage},
	pod_operations::PodContext,
	runner::RunnerTransport,
};
use crate::{Error, OutsideTx, Result};
use aidash_domain::tool::script::{ScriptLanguage, ScriptToolConfig};
pub use aidash_runner_protocol::script as protocol;
use async_trait::async_trait;
use protocol::{
	self as script, ScriptArtifact, ScriptProgram, ScriptReceipt, ScriptRun, ScriptRunLanguage,
	ScriptStatus, ScriptStop, ScriptTest,
};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

/// How long past a script's own limit the Runner may take to report its end.
const GRACE: Duration = Duration::from_secs(60);
/// Failed requests in a row before the outcome counts as unknown.
const LOST_ANSWERS: u32 = 5;
const RETRY: Duration = Duration::from_secs(1);
/// Between two looks at a Pod whose files are still being copied in.
const STAGING: Duration = Duration::from_secs(2);

/// What the Runner executes for a registered version. Its example tests and its
/// calls run the same program.
pub fn program(config: &ScriptToolConfig, artifacts: Vec<ScriptArtifact>) -> ScriptProgram {
	ScriptProgram {
		language: match config.language {
			ScriptLanguage::Python => ScriptRunLanguage::Python,
			ScriptLanguage::Shell => ScriptRunLanguage::Shell,
			ScriptLanguage::TypeScript => ScriptRunLanguage::TypeScript,
		},
		source: config.source.clone(),
		effects: config.declared_effects.clone(),
		bundled_app: config.bundled_app.is_some(),
		image: config.image.clone(),
		artifacts,
	}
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

/// Runs one example test and waits for its receipt. A test has no effects, so a
/// failure here means only that the example was not tested.
pub async fn run_test(
	outside: &mut OutsideTx,
	runner: &dyn RunnerTransport,
	test: &ScriptTest,
) -> Result<ScriptReceipt> {
	let body = serde_json::to_value(test)?;
	let deadline = Instant::now() + Duration::from_secs(test.seconds.get().into()) + GRACE;
	loop {
		let reply = runner
			.request(outside, "POST", script::TEST_PATH, Some(&body))
			.await?;
		let receipt: ScriptReceipt = serde_json::from_value(reply).map_err(|_| {
			Error::upstream(
				crate::upstream::Service::Runner,
				"test Script tool",
				"the answer is not a Script receipt",
			)
		})?;
		let receipt = checked(receipt, test.operation_id).map_err(|reason| {
			Error::upstream(crate::upstream::Service::Runner, "test Script tool", reason)
		})?;
		if receipt.status != ScriptStatus::Running {
			return Ok(receipt);
		}
		if Instant::now() >= deadline {
			return Err(Error::upstream(
				crate::upstream::Service::Runner,
				"test Script tool",
				"the Runner did not end the test in time",
			));
		}
		tokio::time::sleep(RETRY).await;
	}
}

/// Starts the Pod a command needs and waits for it. Nothing of the script has
/// run when this fails, so the caller may start again later.
pub async fn ready(outside: &mut OutsideTx, pod: &PodContext) -> Result<()> {
	loop {
		match pod.ensure(outside).await {
			Ok(_) => return Ok(()),
			// The copy is a job of its own and ends by itself (#1424).
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::SpaceBaseStaging,
				..
			}) => tokio::time::sleep(STAGING).await,
			Err(ExecutionPodError::Remote { code, message, .. }) => {
				return Err(Error::Port(match pod.refused(&code, &message).await {
					Some(wait) => Box::new(wait),
					None => Box::new(PodOutage {
						code,
						message,
						may_have_run: false,
					}),
				}));
			}
			// These already say when to try again.
			Err(ExecutionPodError::Transport(
				error @ (Error::Port(_) | Error::TaskPodCapacityPending(_)),
			)) => return Err(error),
			Err(ExecutionPodError::Transport(error)) => {
				return Err(Error::ToolNotDelivered {
					message: error.to_string(),
					retry_after: None,
				});
			}
		}
	}
}

/// Whether a Runner answer proves that it did not take the request. A server
/// failure or an answer nobody can read does not.
fn proves_refusal(error: &ExecutionPodError) -> bool {
	matches!(
		error,
		ExecutionPodError::Remote { code, call, .. }
			if *code != ExecutionPodErrorCode::RunnerProtocolMismatch
				&& call.as_ref().is_none_or(|call| (400..500).contains(&call.status))
	)
}

/// Runs one Script tool command and waits for its end. Repeating a request is
/// safe because the Runner keys it by the invocation's ID. `resumed` says that
/// an earlier worker may already have sent it, so a refusal proves nothing.
pub async fn run_command(
	outside: &mut OutsideTx,
	pod: &dyn ExecutionPodRuntime,
	run: &ScriptRun,
	resumed: bool,
) -> ScriptOutcome {
	let limit = Duration::from_secs(run.seconds.get().into()) + GRACE;
	let command = PodCommand { pod, run };
	follow(outside, run.operation_id, limit, resumed, &command).await
}

/// One Script command on the Runner. Each request borrows the caller's
/// [`OutsideTx`] until it is answered.
#[async_trait]
trait Command: Send + Sync {
	/// Starts the command, or asks how it is doing.
	async fn ask(
		&self,
		outside: &mut OutsideTx,
	) -> std::result::Result<ScriptReceipt, ExecutionPodError>;
	/// The receipt of a confirmed stop.
	async fn stop(&self, outside: &mut OutsideTx) -> Option<ScriptReceipt>;
}

struct PodCommand<'a> {
	pod: &'a dyn ExecutionPodRuntime,
	run: &'a ScriptRun,
}

#[async_trait]
impl Command for PodCommand<'_> {
	async fn ask(
		&self,
		outside: &mut OutsideTx,
	) -> std::result::Result<ScriptReceipt, ExecutionPodError> {
		self.pod.script_run(outside, self.run).await
	}
	async fn stop(&self, outside: &mut OutsideTx) -> Option<ScriptReceipt> {
		stop_command(outside, self.pod, self.run).await
	}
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
		match command.ask(outside).await {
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
			Err(error @ ExecutionPodError::Remote { .. }) => {
				if !taken && proves_refusal(&error) {
					return ScriptOutcome::Refused(error.to_string());
				}
				break error.to_string();
			}
			Err(ExecutionPodError::Transport(error)) => {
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
		Some(receipt) => ScriptOutcome::Ended(receipt),
		None => ScriptOutcome::Unknown(reason),
	}
}

/// Ends the command and returns its receipt once no process is left.
pub async fn stop_command(
	outside: &mut OutsideTx,
	pod: &dyn ExecutionPodRuntime,
	run: &ScriptRun,
) -> Option<ScriptReceipt> {
	let stop = ScriptStop {
		operation_id: run.operation_id,
		scratch_space_id: run.scratch_space_id,
		run_id: run.run_id,
	};
	let receipt = pod.script_stop(outside, &stop).await.ok()?;
	checked(receipt, run.operation_id)
		.ok()
		.filter(|receipt| receipt.status != ScriptStatus::Running)
}

#[cfg(test)]
mod tests;
