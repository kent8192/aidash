//! Sign-in uses a second job with the same account profile and no Task prompt.
use super::{State, acknowledge, authorize_scope, persist, state_matches, verify_observation};
use crate::{
	Error, Result,
	ports::capabilities::{
		reconciliation::{OperationReconciliationRepository, in_scope},
		runner::RunnerTransport,
	},
};
use aidash_domain::{
	capabilities::operations::reconciliation::Snapshot,
	external_agent::{
		Harness, JOBS_PATH, SIGN_IN_SECONDS,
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
}

impl Login {
	pub(super) fn new() -> Self {
		Self {
			job_id: Uuid::new_v4(),
			submitted: false,
			request: None,
			completed: None,
		}
	}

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
			let request_id = self.request;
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
					let before = operation.state.clone();
					if !cancelling && let Some(request) = request_id {
						scope
							.close_external_agent_sign_in(request, signed_in)
							.await?;
					}
					finish(&mut operation, signed_in, cancelling, true);
					persist(scope, &operation, &before).await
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
			runner.request(outside, "GET", &path, None).await?
		} else {
			// The original reply and Run history were committed before the
			// sign-in job was prepared. Repeating either call is idempotent.
			acknowledge(outside, runner, expected.id).await?;
			let body = json!({"operation_id":self.job_id,"profile_id":expected.input["profile_id"],
				"job":{"harness":expected.input["job"]["harness"], "timeout_seconds":SIGN_IN_SECONDS + 90,
					"request":{"operation":"authenticate"}}});
			runner
				.request(outside, "POST", JOBS_PATH, Some(&body))
				.await?
		};
		let observed = verify_observation(self.job_id, observed)?;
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
			let challenge = match runner
				.request(outside, "GET", &format!("{path}/auth"), None)
				.await
			{
				Ok(value) => Some(value),
				Err(Error::NotFound(_)) => None,
				Err(error) => return Err(error),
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
				let before = operation.state.clone();
				if matches!(observed.state, State::Absent) {
					finish(&mut operation, false, cancelling, false);
					return persist(scope, &operation, &before).await;
				}
				if let Some(harness_raw) = &open_sign_in_harness {
					let request = scope
						.open_external_agent_sign_in(operation.id, self.job_id, harness_raw)
						.await?;
					self.request = Some(request);
				}
				operation.result["login"] = serde_json::to_value(&self)?;
				persist(scope, &operation, &before).await
			})
		})
		.await
	}
}

fn finish(
	operation: &mut Snapshot,
	signed_in: bool,
	cancelling: bool,
	termination_confirmed: bool,
) {
	operation.state = if cancelling { "cancelled" } else { "failed" }.into();
	operation.result["status"] = json!(if cancelling {
		"cancelled"
	} else if signed_in {
		"authenticated"
	} else {
		"authentication_required"
	});
	operation.result["sign_in_completed"] = json!(signed_in);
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
