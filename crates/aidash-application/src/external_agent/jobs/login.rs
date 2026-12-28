//! Sign-in uses a second job with the same account profile and no Task prompt.
use super::{
	RunnerCapabilities, State, acknowledge, authorize_scope, merge_direct_control_completion,
	reattach_control_if_awaiting,
	persist, state_matches, verify_observation,
};
use crate::{
	Error, Result,
	ports::capabilities::{
		execution_pod::ExecutionPodErrorCode as Code,
		reconciliation::{
			OperationReconciliationRepository, OperationReconciliationScope, SignInEnd, SignInWait,
			in_scope,
		},
		runner::RunnerTransport,
	},
};
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	capabilities::operations::reconciliation::Snapshot,
	external_agent::{
		AcpProfileMode, Harness, JOBS_PATH, SIGN_IN_SECONDS,
		sign_in::{Challenge, validate_challenge},
	},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
pub(super) struct Login {
	pub(super) job_id: Uuid,
	pub(super) submitted: bool,
	pub(super) request: Option<Uuid>,
	pub(super) completed: Option<bool>,
	/// Another job drives the account's sign-in, and `job_id` was never sent.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub(super) waiting: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) runner_capabilities: Option<RunnerCapabilities>,
}

impl Login {
	pub(super) fn new(runner_capabilities: Option<RunnerCapabilities>) -> Self {
		Self {
			job_id: Uuid::new_v4(),
			submitted: false,
			request: None,
			completed: None,
			waiting: false,
			runner_capabilities,
		}
	}

	/// Wait for the sign-in that another job drives, and end the Operation as its
	/// own sign-in would have. If the other job stops, this one takes over.
	pub(super) async fn wait(
		mut self,
		scope: &mut dyn OperationReconciliationScope,
		operation: &mut Snapshot,
		cancelling: bool,
	) -> Result<()> {
		if cancelling {
			scope.external_agent_leave_sign_in(operation.id).await?;
			finish(operation, SignInEnd::Abandoned, true, true);
			return Ok(());
		}
		let harness = serde_json::from_value::<Harness>(operation.input["job"]["harness"].clone())?;
		let started_with = match operation.result["credential_generation"]
			.as_u64()
			.or_else(|| operation.input["credential_generation"].as_u64())
		{
			Some(generation) => generation,
			None => scope.external_agent_credential_generation(harness).await?,
		};
		self.waiting = match scope
			.external_agent_await_sign_in(operation.id, self.job_id, harness, started_with)
			.await?
		{
			SignInWait::Waiting => true,
			SignInWait::Own => false,
			SignInWait::Renewed => {
				finish(operation, SignInEnd::SignedIn, false, true);
				return Ok(());
			}
			SignInWait::Declined => {
				finish(operation, SignInEnd::Declined, false, true);
				return Ok(());
			}
		};
		operation.state = OperationState::Running;
		operation.result["login"] = serde_json::to_value(&self)?;
		Ok(())
	}

	#[allow(clippy::too_many_arguments)]
	pub(super) async fn drive(
		mut self,
		outside: &mut crate::OutsideTx,
		repository: &dyn OperationReconciliationRepository,
		runner: &dyn RunnerTransport,
		snapshot: &Snapshot,
		expected: &Snapshot,
		cancelling: bool,
		declined: bool,
	) -> Result<()> {
		if let Some(signed_in) = self.completed {
			acknowledge(outside, runner, self.job_id).await?;
			let _ = repository
				.direct_control_finish(outside, snapshot, self.job_id)
				.await;
			return in_scope(repository, outside, snapshot, move |scope, _| {
				Box::pin(async move {
					let Some((loaded, current_cancelling)) =
						authorize_scope(scope, expected.id, snapshot.run_id).await?
					else {
						return Ok(());
					};
					let mut operation = loaded.operation;
					if !state_matches(&operation, expected, current_cancelling, cancelling) {
						return Ok(());
					}
					let before = operation.state;
					let end = match (signed_in, cancelling, declined) {
						(true, ..) => SignInEnd::SignedIn,
						(false, true, _) => SignInEnd::Abandoned,
						(false, false, true) => SignInEnd::Declined,
						(false, false, false) => SignInEnd::Expired,
					};
					self.end(scope, &operation, end).await?;
					finish(&mut operation, end, cancelling, true);
					persist(scope, &mut operation, before).await
				})
			})
			.await;
		}
		let path = format!("{JOBS_PATH}/{}", self.job_id);
		let observed = if cancelling || declined {
			runner
				.request(outside, "POST", &format!("{path}/cancel"), None)
				.await?
		} else if self.submitted {
			let observed = runner.request(outside, "GET", &path, None).await?;
			reattach_control_if_awaiting(
				outside,
				repository,
				runner,
				snapshot,
				&path,
				self.job_id,
				observed,
			)
			.await?
		} else {
			// The original reply and Run history were committed before the
			// sign-in job was prepared. Repeating either call is idempotent.
			acknowledge(outside, runner, expected.id).await?;
			let mut body = json!({"operation_id":self.job_id,"profile_id":expected.input["profile_id"],
				"tenant":snapshot.tenant,
				"job":{"harness":expected.input["job"]["harness"], "timeout_seconds":SIGN_IN_SECONDS + 90,
					"request":{"operation":"authenticate"}}});
			if let Some(capabilities) = &self.runner_capabilities {
				body["profile_mode"] = json!(AcpProfileMode::MasterSerialized);
				if capabilities.credential_generation
					&& let Some(generation) = expected.input["credential_generation"].as_u64()
				{
					body["credential_generation"] = json!(generation);
				}
				if capabilities.direct_control
					&& let Some(control) = repository
						.prepare_external_agent_direct_control(
							outside,
							snapshot,
							self.job_id,
							AcpProfileMode::MasterSerialized,
							&body["job"],
							&[],
							None,
						)
						.await?
				{
					body["control"] = serde_json::to_value(control)?;
				}
			}
			runner
				.request(outside, "POST", JOBS_PATH, Some(&body))
				.await?
		};
		let mut observed = verify_observation(self.job_id, observed)?;
		if matches!(observed.state, State::Completed | State::Uncertain)
			&& observed.reply.is_none()
			&& let Some(payload) = repository
				.direct_control_completion(outside, snapshot, self.job_id)
				.await?
		{
			merge_direct_control_completion(&mut observed, payload)?;
		}
		self.submitted = true;
		if observed.state.settled() {
			// Commit the receipt outcome before acknowledging it, so an
			// interruption cannot erase proof that sign-in succeeded.
			self.completed = Some(
				matches!(observed.state, State::Completed)
					&& observed
						.reply
						.is_some_and(|reply| reply.status == "authenticated"),
			);
		}
		let mut open_sign_in_harness = None;
		if !cancelling
			&& !matches!(observed.state, State::Absent)
			&& self.request.is_none()
			&& matches!(observed.state, State::Dispatching)
		{
			let harness_raw = expected.input["job"]["harness"]
				.as_str()
				.ok_or_else(|| Error::Invalid("invalid External Agent selection".into()))?;
			let harness: Harness = serde_json::from_value(expected.input["job"]["harness"].clone())
				.map_err(|_| Error::Invalid("invalid External Agent selection".into()))?;
			let challenge = if let Some(direct) = repository
				.direct_control_sign_in_challenge(outside, snapshot, self.job_id)
				.await?
			{
				direct.ok()
			} else {
				match runner
					.request(outside, "GET", &format!("{path}/auth"), None)
					.await
				{
					Ok(value) => Some(value),
					// The harness has not written its challenge yet.
					Err(error) if error.runner_code() == Some(&Code::PodUnavailable) => None,
					Err(error) => return Err(error),
				}
			};
			if let Some(value) = challenge {
				let parsed: Challenge = serde_json::from_value(value).map_err(|_| {
					Error::Invalid("invalid External Agent sign-in challenge".into())
				})?;
				validate_challenge(harness, &parsed)?;
				open_sign_in_harness = Some(harness_raw.to_owned());
			}
		}

		in_scope(repository, outside, snapshot, move |scope, _| {
			Box::pin(async move {
				let Some((loaded, current_cancelling)) =
					authorize_scope(scope, expected.id, snapshot.run_id).await?
				else {
					return Ok(());
				};
				let mut operation = loaded.operation;
				if !state_matches(&operation, expected, current_cancelling, cancelling) {
					return Ok(());
				}
				let before = operation.state;
				if matches!(observed.state, State::Absent) {
					let end = if cancelling {
						SignInEnd::Abandoned
					} else {
						SignInEnd::Expired
					};
					self.end(scope, &operation, end).await?;
					finish(&mut operation, end, cancelling, false);
					return persist(scope, &mut operation, before).await;
				}
				if let Some(harness_raw) = &open_sign_in_harness {
					let request = scope
						.open_external_agent_sign_in(operation.id, self.job_id, harness_raw)
						.await?;
					self.request = Some(request);
				}
				operation.result["login"] = serde_json::to_value(&self)?;
				persist(scope, &mut operation, before).await
			})
		})
		.await
	}

	/// The Runner that held the sign-in job is gone. Its proof about the original
	/// prompt was saved before the sign-in started, so it still stands.
	pub(super) async fn abandon(
		&self,
		scope: &mut dyn OperationReconciliationScope,
		operation: &mut Snapshot,
	) -> Result<()> {
		self.end(scope, operation, SignInEnd::Abandoned).await?;
		finish(operation, SignInEnd::Abandoned, false, false);
		Ok(())
	}

	async fn end(
		&self,
		scope: &mut dyn OperationReconciliationScope,
		operation: &Snapshot,
		end: SignInEnd,
	) -> Result<()> {
		let harness = serde_json::from_value::<Harness>(operation.input["job"]["harness"].clone())?;
		scope
			.external_agent_sign_in_ended(self.job_id, self.request, harness, end)
			.await
	}
}

fn finish(operation: &mut Snapshot, end: SignInEnd, cancelling: bool, termination_confirmed: bool) {
	let signed_in = end == SignInEnd::SignedIn;
	operation.state = if cancelling {
		OperationState::Cancelled
	} else if operation.result["prompt_queued"] == false {
		OperationState::Failed
	} else {
		// Signing in does not settle what the queued prompt already did.
		OperationState::Uncertain
	};
	operation.result["status"] = json!(if cancelling {
		"cancelled"
	} else if signed_in {
		"authenticated"
	} else {
		"authentication_required"
	});
	operation.result["sign_in_completed"] = json!(signed_in);
	operation.result["sign_in_outcome"] = json!(end);
	operation.result["retry_after_sign_in"] =
		json!(signed_in && operation.result["prompt_queued"] == false);
	operation.result["termination_confirmed"] = json!(termination_confirmed);
	if signed_in {
		operation.result["message"] = json!(if operation.result["retry_after_sign_in"] == true {
			"Sign-in completed. The earlier prompt did not reach the adapter. You can send the authorized delegation again."
		} else {
			"Sign-in completed. The earlier prompt was queued. Check its outcome before sending the same work again."
		});
	}
	operation
		.result
		.as_object_mut()
		.expect("operation result")
		.remove("login");
}

pub fn job(result: &Value) -> Option<Uuid> {
	serde_json::from_value::<Login>(result["login"].clone())
		.ok()
		.map(|login| login.job_id)
}
